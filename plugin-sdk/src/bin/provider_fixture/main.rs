//! Deterministic `timbre-provider-v1` fixture plugin used for E2E tests.
//!
//! Exercises `sdk::init()` stdout redirection, unary JSON operations, streaming
//! byte/timed delivery with flow-control credits, direct HTTP/HLS locators,
//! credential rotation notices, and fault-injection hooks (`slow`, `stall`,
//! `crash`, `crash_mid`).

#![forbid(unsafe_code)]

mod catalog;
mod discovery;
mod setup;

use catalog::{
    ARCHIVE_AUDIO, DEFAULT_CRASH_OFFSET, DEFAULT_TIMED_BYTES, FIXTURE_TRACK_SIZE, catalog_items,
    locate_track, lookup_item, param_str, param_u64, strip_prefix,
};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;
use timbre_provider_sdk::{
    AuthKind, Capability, DataWriter, Delivery, MAX_DATA_FRAME, PROTOCOL_VERSION, PluginError,
    PluginHello, ProviderHandler, Request, RequestCtx, ResponseOutcome,
};

fn pattern_byte(pos: u64) -> u8 {
    let mixed = (pos ^ (pos >> 8) ^ (pos >> 16))
        .wrapping_mul(31)
        .wrapping_add(17);
    let [low, ..] = mixed.to_le_bytes();
    low
}

fn fill_pattern(buf: &mut [u8], start_offset: u64) {
    for (idx, slot) in buf.iter_mut().enumerate() {
        let delta = u64::try_from(idx).unwrap_or(0);
        *slot = pattern_byte(start_offset.wrapping_add(delta));
    }
}

fn stream_pattern(
    mut writer: DataWriter,
    start_pos: u64,
    total_len: u64,
    crash_at: Option<u64>,
) -> Result<(), PluginError> {
    let chunk_cap = usize::try_from(MAX_DATA_FRAME).unwrap_or(16_384);
    let mut buf = vec![0_u8; chunk_cap];
    let mut pos = start_pos;
    let mut remaining = total_len;
    while remaining > 0 {
        if writer.is_cancelled() {
            return Err(PluginError::cancelled());
        }
        let mut step = usize::try_from(remaining)
            .unwrap_or(chunk_cap)
            .min(chunk_cap);
        if let Some(limit) = crash_at {
            if pos >= limit {
                writer.flush_pipe();
                std::process::exit(43);
            }
            step = step.min(usize::try_from(limit - pos).unwrap_or(step));
        }
        let Some(slice) = buf.get_mut(..step) else {
            return Err(PluginError::internal("buffer slice out of bounds"));
        };
        fill_pattern(slice, pos);
        writer.write_chunk(slice)?;
        let step_u64 = u64::try_from(step).unwrap_or(0);
        pos = pos.saturating_add(step_u64);
        remaining = remaining.saturating_sub(step_u64);
        if let Some(limit) = crash_at
            && pos >= limit
        {
            writer.flush_pipe();
            std::process::exit(43);
        }
    }
    writer.finish()
}

/// Serve a byte range of [`ARCHIVE_AUDIO`].
fn read_archive_audio(params: &Value) -> ResponseOutcome {
    let total = ARCHIVE_AUDIO.len();
    let offset = param_u64(params, "offset")
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0)
        .min(total);
    let len = param_u64(params, "len")
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(total);
    let end = offset.saturating_add(len).min(total);
    ResponseOutcome::stream(None, move |mut writer| {
        let chunk = usize::try_from(MAX_DATA_FRAME).unwrap_or(16_384);
        for piece in ARCHIVE_AUDIO
            .get(offset..end)
            .unwrap_or_default()
            .chunks(chunk)
        {
            if writer.is_cancelled() {
                return Err(PluginError::cancelled());
            }
            writer.write_chunk(piece)?;
        }
        writer.finish()
    })
}

struct FixtureProvider;

/// `TIMBRE_FIXTURE_LEGACY` advertises only the original six operations, the
/// way plugins built before the discovery operations do.
fn capabilities() -> Vec<Capability> {
    let mut caps = vec![
        Capability::Search,
        Capability::Fetch,
        Capability::Collections,
        Capability::Locate,
        Capability::Read,
        Capability::Timed,
    ];
    if std::env::var_os("TIMBRE_FIXTURE_LEGACY").is_none() {
        caps.extend([
            Capability::Lyrics,
            Capability::Album,
            Capability::Artist,
            Capability::Related,
            Capability::Station,
            Capability::LibraryWrite,
            Capability::TypedCollections,
            Capability::Mixes,
        ]);
    }
    caps
}

impl FixtureProvider {
    fn handle_search(ctx: &RequestCtx, params: &Value) -> Result<ResponseOutcome, PluginError> {
        setup::require_token()?;
        let empty = || json!({"items": [], "total": 0, "has_more": false, "degraded": null});
        match param_str(params, &["query"]).unwrap_or_default() {
            "crash" => std::process::exit(42),
            "stall" => {
                thread::sleep(Duration::from_secs(60));
                return Ok(ResponseOutcome::json(empty()));
            }
            "slow" => {
                for _ in 0..1_500 {
                    if ctx.is_cancelled() {
                        return Err(PluginError::cancelled());
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            "empty" => return Ok(ResponseOutcome::json(empty())),
            _ => {}
        }
        if let Some(delay) = std::env::var("TIMBRE_FIXTURE_SEARCH_DELAY_MS")
            .ok()
            .and_then(|ms| ms.parse::<u64>().ok())
        {
            for _ in 0..delay.div_ceil(20) {
                if ctx.is_cancelled() {
                    return Err(PluginError::cancelled());
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        catalog::append_log("TIMBRE_FIXTURE_SEARCH_LOG", "search");
        let listed: &[&str] = if catalog::alt_preview().is_some() {
            &[
                "alt1",
                "alt2",
                "alt3",
                "alt_broken1",
                "t1",
                "t2",
                "drm1",
                "al1",
            ]
        } else {
            &["t1", "t2", "drm1", "al1"]
        };
        let items_all = catalog_items(listed);
        let total = items_all.len();
        let offset = param_u64(params, "offset")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let limit = param_u64(params, "limit")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(total);
        let items: Vec<Value> = items_all.into_iter().skip(offset).take(limit).collect();
        let has_more = offset.saturating_add(items.len()) < total;
        Ok(ResponseOutcome::json(json!({
            "items": items, "total": total, "has_more": has_more, "degraded": null
        })))
    }

    fn handle_fetch(params: &Value) -> Result<ResponseOutcome, PluginError> {
        let Some(refs) = params.get("refs").and_then(Value::as_array) else {
            return Err(PluginError::invalid_request("missing refs array"));
        };
        let items: Vec<Value> = refs
            .iter()
            .filter_map(|e| {
                e.as_str()
                    .or_else(|| param_str(e, &["id", "native"]))
                    .and_then(lookup_item)
            })
            .collect();
        Ok(ResponseOutcome::json(json!({ "items": items })))
    }

    fn handle_collection_items(params: &Value) -> Result<ResponseOutcome, PluginError> {
        let raw = param_str(params, &["collection", "id", "native"])
            .ok_or_else(|| PluginError::invalid_request("missing collection id"))?;
        if strip_prefix(raw) != "pl1" {
            return Err(PluginError::not_found(format!("unknown collection {raw}")));
        }
        Ok(ResponseOutcome::json(json!({
            "items": catalog_items(&["t1", "t2", "drm1"]), "total": 3, "has_more": false
        })))
    }

    fn handle_read(params: &Value) -> Result<ResponseOutcome, PluginError> {
        let raw = param_str(params, &["native", "id"])
            .ok_or_else(|| PluginError::invalid_request("missing track native id"))?;
        let native = strip_prefix(raw);
        if native == "arc1" {
            return Ok(read_archive_audio(params));
        }
        if !matches!(
            native,
            "t1" | "crash_mid" | "alt1" | "alt2" | "alt3" | "flaky1" | "alt_broken1"
        ) {
            return Err(PluginError::not_found(format!(
                "unsupported read: {native}"
            )));
        }
        let offset = param_u64(params, "offset").unwrap_or(0);
        if offset > FIXTURE_TRACK_SIZE {
            return Err(PluginError::invalid_request("offset exceeds track size"));
        }
        let avail = FIXTURE_TRACK_SIZE - offset;
        let total_len = param_u64(params, "len").unwrap_or(avail).min(avail);
        let crash_at = param_u64(params, "crash_at_offset")
            .or_else(|| (native == "crash_mid").then_some(DEFAULT_CRASH_OFFSET));
        Ok(ResponseOutcome::stream(None, move |writer| {
            stream_pattern(writer, offset, total_len, crash_at)
        }))
    }

    fn handle_timed(params: &Value) -> Result<ResponseOutcome, PluginError> {
        let native = strip_prefix(param_str(params, &["native", "id"]).unwrap_or("t2"));
        if native != "t2" && native != "t1" {
            return Err(PluginError::not_found(format!(
                "unsupported timed: {native}"
            )));
        }
        let actual_start_ms = (param_u64(params, "offset_ms").unwrap_or(0) / 1_000) * 1_000;
        let total_len = param_u64(params, "len").unwrap_or(DEFAULT_TIMED_BYTES);
        let initial = json!({
            "container": "mp3", "codec": "mp3", "actual_start_ms": actual_start_ms
        });
        Ok(ResponseOutcome::stream(Some(initial), move |writer| {
            stream_pattern(writer, actual_start_ms, total_len, None)
        }))
    }

    fn handle_refresh(ctx: &RequestCtx, req: &Request) -> Result<ResponseOutcome, PluginError> {
        let account = req
            .account
            .as_ref()
            .map(|a| a.id.clone())
            .or_else(|| param_str(&req.params, &["account"]).map(str::to_owned))
            .unwrap_or_else(|| "fixture-acct-1".to_owned());
        let prev_gen = req
            .account
            .as_ref()
            .map(|a| a.version)
            .or_else(|| param_u64(&req.params, "generation"))
            .unwrap_or(1);
        let next_gen = prev_gen.saturating_add(1);
        let accepted = ctx.emit_credentials_updated(
            account.clone(),
            next_gen,
            format!("refreshed-cred-gen-{next_gen}"),
        )?;
        Ok(ResponseOutcome::json(json!({
            "account": account, "generation": next_gen, "refreshed": true, "accepted": accepted
        })))
    }

    fn handle_env_has(params: &Value) -> Result<ResponseOutcome, PluginError> {
        let name = param_str(params, &["name"])
            .filter(|k| !k.is_empty())
            .ok_or_else(|| PluginError::invalid_request("missing env name"))?;
        Ok(ResponseOutcome::json(
            json!({ "present": std::env::var_os(name).is_some() }),
        ))
    }

    fn handle_art_url(params: &Value) -> Result<ResponseOutcome, PluginError> {
        let art_key = param_str(params, &["art_key"])
            .filter(|k| !k.is_empty())
            .ok_or_else(|| PluginError::invalid_request("missing art_key"))?;
        let base = std::env::var("TIMBRE_FIXTURE_ART_BASE")
            .unwrap_or_else(|_| "https://cdn.fixture.invalid".to_owned());
        let trimmed = base.trim_end_matches('/');
        Ok(ResponseOutcome::json(json!({
            "url": format!("{trimmed}/{art_key}.png"),
            "expires_at_ms": 4_102_444_800_000_u64
        })))
    }
}

impl ProviderHandler for FixtureProvider {
    fn hello(&self) -> PluginHello {
        PluginHello {
            protocol: PROTOCOL_VERSION,
            provider_id: std::env::var("TIMBRE_FIXTURE_PROVIDER_ID")
                .unwrap_or_else(|_| "fixture".to_owned()),
            display_name: "Fixture Provider".to_owned(),
            plugin_version: "0.1.0".to_owned(),
            auth_kind: AuthKind::OAuthPkce,
            deliveries: vec![Delivery::Bytes, Delivery::Timed, Delivery::ClientDrm],
            capabilities: capabilities(),
            fetch_hosts: vec!["cdn.fixture.invalid".to_owned()],
            account_optional: std::env::var_os("TIMBRE_FIXTURE_ACCOUNT_OPTIONAL").is_some(),
            config_fields: setup::config_fields(),
            auth_hints: setup::auth_hints(),
        }
    }

    fn handle_request(
        &self,
        ctx: &RequestCtx,
        req: Request,
    ) -> Result<ResponseOutcome, PluginError> {
        match req.op.as_str() {
            "search" => Self::handle_search(ctx, &req.params),
            "fetch" => Self::handle_fetch(&req.params),
            "collections" => discovery::collections(&req.params),
            "lyrics" => discovery::lyrics(&req.params),
            "album" => discovery::album(&req.params),
            "artist" => discovery::artist(&req.params),
            "related" => discovery::related(&req.params),
            "station" => discovery::station(&req.params),
            "mixes" => Ok(discovery::mixes()),
            "library.write" => discovery::library_write(&req.params),
            "collection_items" => Self::handle_collection_items(&req.params),
            "locate" => locate_track(&req.params).map(ResponseOutcome::json),
            "read" => Self::handle_read(&req.params),
            "timed" => Self::handle_timed(&req.params),
            "account.begin_link" => Ok(setup::begin_link(&req.params)),
            "account.complete_link" => setup::complete_link(&req.params),
            "account.refresh" => Self::handle_refresh(ctx, &req),
            "art.url" => Self::handle_art_url(&req.params),
            "env.has" => Self::handle_env_has(&req.params),
            other => Err(PluginError::invalid_request(format!("unknown op {other}"))),
        }
    }
}

fn main() -> ExitCode {
    let pipes = match timbre_provider_sdk::init() {
        Ok(pipes) => pipes,
        Err(err) => {
            let _ = writeln!(io::stderr(), "provider-fixture init failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    #[expect(
        clippy::print_stdout,
        reason = "intentional post-init stdout write verifying claim_ipc redirects stdout to stderr"
    )]
    {
        println!("rogue stdout test");
    }

    if let Err(err) = timbre_provider_sdk::run(pipes, FixtureProvider) {
        let _ = writeln!(io::stderr(), "provider-fixture runtime failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
