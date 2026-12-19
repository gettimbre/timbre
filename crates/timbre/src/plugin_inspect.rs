//! Configured plugin pin inspection shared by `plugin`, `doctor`, and `status`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use timbre_edge_config::{Config, serde};
use timbre_edge_release::{plugin_binary, sha256_file};
use timbre_kernel::Ctx;

#[derive(Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
pub(crate) struct ProvidersFileSection {
    pub(crate) plugins: BTreeMap<String, PluginFileEntry>,
}

#[derive(Clone, Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
pub(crate) struct PluginFileEntry {
    pub(crate) enabled: Option<bool>,
    pub(crate) binary: String,
    pub(crate) sha256: String,
}

impl PluginFileEntry {
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// Configured plugin snapshot inspected by `plugin`, `doctor`, and `status`.
pub(crate) struct ConfiguredPlugin {
    pub(crate) id: String,
    pub(crate) enabled: bool,
    pub(crate) binary: PathBuf,
    pub(crate) pinned_sha256: String,
    pub(crate) state: PinState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PinState {
    Ok,
    MissingBinary,
    Mismatch { actual: String },
    Error(String),
}

impl PinState {
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::MissingBinary => "missing",
            Self::Mismatch { .. } => "mismatch",
            Self::Error(_) => "error",
        }
    }
}

pub(crate) fn inspect_configured(ctx: &Ctx) -> Vec<ConfiguredPlugin> {
    let Some(cfg) = ctx.resource::<Config>() else {
        return Vec::new();
    };
    let section: ProvidersFileSection = cfg.section("providers").unwrap_or_default();
    let cfg_dir = cfg.path().and_then(Path::parent);
    section
        .plugins
        .into_iter()
        .map(|(id, entry)| {
            let binary = plugin_binary(cfg_dir, &entry.binary)
                .unwrap_or_else(|_| PathBuf::from(&entry.binary));
            let state = if binary.is_file() {
                match sha256_file(&binary) {
                    Ok(actual) if actual.eq_ignore_ascii_case(entry.sha256.trim()) => PinState::Ok,
                    Ok(actual) => PinState::Mismatch { actual },
                    Err(err) => PinState::Error(err.public_message().to_owned()),
                }
            } else {
                PinState::MissingBinary
            };
            ConfiguredPlugin {
                id,
                enabled: entry.is_enabled(),
                binary,
                pinned_sha256: entry.sha256,
                state,
            }
        })
        .collect()
}
