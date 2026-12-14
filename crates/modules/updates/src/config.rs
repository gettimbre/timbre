//! The `[updates]` section and where the check cache lives.

use std::path::PathBuf;
use timbre_edge_config::{Config, ServerSection, serde};
use timbre_kernel::{Ctx, Fallible};

/// Set to `1` (or `true`, `yes`) to turn the background check off whatever
/// the config says.
pub(crate) const NO_CHECK_ENV: &str = "TIMBRE_NO_UPDATE_CHECK";

#[derive(serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default, deny_unknown_fields)]
struct Section {
    check: bool,
}

impl Default for Section {
    fn default() -> Self {
        Self { check: true }
    }
}

/// Resolved `[updates]` settings.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    /// Whether the background check runs.
    pub(crate) check: bool,
    /// `<data_dir>/updates.json`.
    pub(crate) cache: PathBuf,
}

pub(crate) fn env_disables(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

impl Settings {
    pub(crate) fn load(ctx: &Ctx) -> Fallible<Self> {
        let (section, data_dir) = match ctx.resource::<Config>() {
            Some(config) => {
                let section: Section = config.section("updates")?;
                let server: ServerSection = config.section("server")?;
                (section, server.data_dir)
            }
            None => (Section::default(), ServerSection::default().data_dir),
        };
        let disabled = env_disables(std::env::var(NO_CHECK_ENV).ok().as_deref());
        Ok(Self {
            check: section.check && !disabled,
            cache: PathBuf::from(data_dir).join("updates.json"),
        })
    }
}
