//! RAII audio request ledger emitting `stream.audio_served` once on drop.

use std::time::Instant;

use timbre_kernel::media::{Outcome, RangeAsk};
use timbre_kernel::{Ctx, Level, LogValue};

use crate::log_events;

const MAX_CLIENT_BYTES: usize = 120;

/// Tracks one direct or transcoded audio request and logs `stream.audio_served`
/// exactly once when dropped.
pub(crate) struct Ledger {
    ctx: Ctx,
    started: Instant,
    first_byte_ms: Option<u64>,
    track: String,
    user: Option<String>,
    client: String,
    mode: &'static str,
    codec: String,
    bitrate_kbps: u32,
    outcome: &'static str,
    range: String,
    declared_total: Option<u64>,
    bytes_handed: u64,
    terminal: Option<&'static str>,
}

impl Ledger {
    /// Ledger for a newly opened direct `Asset`.
    ///
    /// Starts in `outcome = "error", end = "error"` so dropping an `Asset` before
    /// calling `Asset::deliver` is always recorded as an error.
    pub(crate) fn for_direct(
        ctx: Ctx,
        started: Instant,
        track: String,
        user: Option<String>,
        codec: String,
        bitrate_kbps: u32,
    ) -> Self {
        Self::for_asset_mode(ctx, started, track, user, "direct", codec, bitrate_kbps)
    }

    /// Ledger for a remote track served directly from the disk stream cache.
    pub(crate) fn for_cached(
        ctx: Ctx,
        started: Instant,
        track: String,
        user: Option<String>,
        codec: String,
        bitrate_kbps: u32,
    ) -> Self {
        Self::for_asset_mode(
            ctx,
            started,
            track,
            user,
            "stream_cache",
            codec,
            bitrate_kbps,
        )
    }

    fn for_asset_mode(
        ctx: Ctx,
        started: Instant,
        track: String,
        user: Option<String>,
        mode: &'static str,
        codec: String,
        bitrate_kbps: u32,
    ) -> Self {
        Self {
            ctx,
            started,
            first_byte_ms: None,
            track,
            user,
            client: String::new(),
            mode,
            codec,
            bitrate_kbps,
            outcome: "error",
            range: "none".to_owned(),
            declared_total: None,
            bytes_handed: 0,
            terminal: Some("error"),
        }
    }

    /// Ledger for a transcoded stream or `head_only` probe.
    pub(crate) fn for_transcode(
        ctx: Ctx,
        started: Instant,
        req: &timbre_kernel::media::TranscodeRequest,
        user: Option<String>,
        bitrate_kbps: u32,
        outcome: &'static str,
        declared_total: Option<u64>,
    ) -> Self {
        Self {
            ctx,
            started,
            first_byte_ms: None,
            track: req.track_id.clone(),
            user,
            client: clip_client(req.client.as_deref()),
            mode: "transcode",
            codec: req.codec.codec_name().to_owned(),
            bitrate_kbps,
            outcome,
            range: "none".to_owned(),
            declared_total,
            bytes_handed: 0,
            terminal: None,
        }
    }

    /// Ledger for a remote timed stream or `HEAD` probe.
    pub(crate) fn for_remote_timed(
        ctx: Ctx,
        started: Instant,
        track: String,
        user: Option<String>,
        codec: String,
        outcome: &'static str,
    ) -> Self {
        Self {
            ctx,
            started,
            first_byte_ms: None,
            track,
            user,
            client: String::new(),
            mode: "remote_timed",
            codec,
            bitrate_kbps: 0,
            outcome,
            range: "none".to_owned(),
            declared_total: None,
            bytes_handed: 0,
            terminal: None,
        }
    }

    /// Transition a direct `Asset` ledger once `Asset::deliver` is called.
    pub(crate) fn set_delivery(
        &mut self,
        outcome: Outcome,
        asked: RangeAsk,
        client: Option<&str>,
        declared_total: Option<u64>,
    ) {
        self.outcome = outcome.as_str();
        self.range = format_range_ask(asked);
        self.client = clip_client(client);
        self.declared_total = declared_total;
        self.terminal = None;
    }

    /// Record bytes handed to the caller; stamps `ttfb_ms` on the first non-empty chunk.
    pub(crate) fn record_bytes(&mut self, len: usize) {
        if len == 0 {
            return;
        }
        if self.first_byte_ms.is_none() {
            self.first_byte_ms = Some(elapsed_ms(self.started));
        }
        self.bytes_handed = self
            .bytes_handed
            .saturating_add(u64::try_from(len).unwrap_or(0));
    }

    /// Mark normal completion (first terminal state wins).
    pub(crate) fn mark_done(&mut self) {
        if self.terminal.is_none() {
            self.terminal = Some("done");
        }
    }

    /// Mark mid-stream error (first terminal state wins).
    pub(crate) fn mark_error(&mut self) {
        if self.terminal.is_none() {
            self.terminal = Some("error");
        }
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        let total_ms = elapsed_ms(self.started);
        let ttfb_ms = self.first_byte_ms.unwrap_or(total_ms);
        let end = if let Some(state) = self.terminal {
            state
        } else if self.declared_total == Some(self.bytes_handed) {
            // Exact-length bodies (including 0-byte bodies) may be dropped by hyper
            // as soon as the final byte is delivered without polling for a trailing None.
            "done"
        } else {
            "aborted"
        };
        let bitrate = u64::from(self.bitrate_kbps);
        let mut fields: Vec<(&'static str, &dyn LogValue)> = vec![
            ("track", &self.track),
            ("client", &self.client),
            ("mode", &self.mode),
            ("codec", &self.codec),
            ("bitrate_kbps", &bitrate),
            ("outcome", &self.outcome),
            ("range", &self.range),
            ("bytes_handed", &self.bytes_handed),
            ("ttfb_ms", &ttfb_ms),
            ("total_ms", &total_ms),
            ("end", &end),
        ];
        if let Some(user) = self.user.as_ref() {
            fields.push(("user", user));
        }
        self.ctx
            .log(Level::Info, &log_events::AUDIO_SERVED, &fields);
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn format_range_ask(asked: RangeAsk) -> String {
    match asked {
        RangeAsk::None => "none".to_owned(),
        RangeAsk::Single(span) => format!("{}-{}", span.start(), span.end()),
        RangeAsk::Multi(count) => format!("multi:{count}"),
        RangeAsk::Invalid => "invalid".to_owned(),
    }
}

fn clip_client(client: Option<&str>) -> String {
    let Some(raw) = client else {
        return String::new();
    };
    let mut out = String::with_capacity(raw.len().min(MAX_CLIENT_BYTES));
    let mut started = false;
    for ch in raw.chars().take(1024) {
        if timbre_kernel::text::is_forbidden_char(ch, false) {
            continue;
        }
        if !started && ch.is_whitespace() {
            continue;
        }
        started = true;
        if out.len() + ch.len_utf8() > MAX_CLIENT_BYTES {
            break;
        }
        out.push(ch);
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out
}
