//! Validated `[stream]` configuration section and internal chunk sizes.

use std::path::PathBuf;
use timbre_edge_config::{Config, ServerSection, serde};
use timbre_kernel::media::TargetCodec;
use timbre_kernel::{Ctx, Fallible};

use crate::cache::{DEFAULT_STREAM_CACHE_MAX_BYTES, StreamCacheConfig};
use crate::failures::StreamFailure;

/// Read size per blocking step for direct file delivery.
pub(crate) const DIRECT_CHUNK_BYTES: usize = 65_536;
/// Target encoded output per blocking step for on-the-fly transcoding.
pub(crate) const TRANSCODE_STEP_BYTES: usize = 32_768;

#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub(crate) max_concurrent_transcodes: usize,
    pub(crate) max_transcodes_per_user: usize,
    pub(crate) max_concurrent_direct: usize,
    pub(crate) max_direct_per_user: usize,
    pub(crate) default_opus_kbps: u32,
    pub(crate) default_mp3_kbps: u32,
    pub(crate) default_aac_kbps: u32,
}

impl Default for Settings {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self {
            max_concurrent_transcodes: cores.min(4),
            max_transcodes_per_user: 4,
            max_concurrent_direct: 256,
            max_direct_per_user: 16,
            default_opus_kbps: 128,
            default_mp3_kbps: 128,
            default_aac_kbps: 128,
        }
    }
}

impl Settings {
    pub(crate) fn load(ctx: &Ctx) -> Fallible<Self> {
        let config = ctx
            .resource::<Config>()
            .ok_or_else(|| StreamFailure::NotConfigured.boxed())?;
        let settings: Self = config.section("stream")?;
        settings.validate()?;
        Ok(settings)
    }

    pub(crate) fn validate(&self) -> Fallible {
        let valid = (1..=64).contains(&self.max_concurrent_transcodes)
            && (1..=32).contains(&self.max_transcodes_per_user)
            && (1..=4096).contains(&self.max_concurrent_direct)
            && (1..=256).contains(&self.max_direct_per_user)
            && (6..=510).contains(&self.default_opus_kbps)
            && (32..=320).contains(&self.default_mp3_kbps)
            && (32..=320).contains(&self.default_aac_kbps);
        if !valid {
            return Err(StreamFailure::InvalidConfig.boxed());
        }
        Ok(())
    }

    pub(crate) const fn default_bitrate(self, target: TargetCodec) -> u32 {
        match target {
            TargetCodec::Opus => self.default_opus_kbps,
            TargetCodec::Mp3 => self.default_mp3_kbps,
            TargetCodec::Aac => self.default_aac_kbps,
        }
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default, deny_unknown_fields)]
struct RawStreamCacheSection {
    enabled: bool,
    dir: Option<String>,
    max_bytes: u64,
}

impl Default for RawStreamCacheSection {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: None,
            max_bytes: DEFAULT_STREAM_CACHE_MAX_BYTES,
        }
    }
}

impl StreamCacheConfig {
    /// Load and validate `[stream_cache]` from `ctx`.
    pub(crate) fn load(ctx: &Ctx) -> Fallible<Self> {
        let config = ctx
            .resource::<Config>()
            .ok_or_else(|| StreamFailure::NotConfigured.boxed())?;
        let raw: RawStreamCacheSection = config.section("stream_cache")?;
        let server: ServerSection = config.section("server")?;
        if raw.enabled && raw.max_bytes == 0 {
            return Err(StreamFailure::InvalidConfig.boxed());
        }
        let dir = match raw.dir {
            Some(path) => {
                if path.trim().is_empty() {
                    return Err(StreamFailure::InvalidConfig.boxed());
                }
                PathBuf::from(path)
            }
            None => PathBuf::from(&server.data_dir).join("stream_cache"),
        };
        Ok(Self {
            enabled: raw.enabled,
            dir,
            max_bytes: raw.max_bytes,
        })
    }
}
