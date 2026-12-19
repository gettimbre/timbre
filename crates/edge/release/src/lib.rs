//! Verified releases: finding the latest GitHub release of a Timbre
//! repository, downloading its assets, checking them against the release's
//! `SHA256SUMS.txt`, unpacking archives and swapping binaries in place.
//!
//! Every URL is built here from compile-time repository slugs and a version
//! that parsed as `vX.Y.Z`; every request goes through an HTTPS-only fetch
//! policy whose host allowlist is checked again on each redirect hop.

#![warn(missing_docs)]

mod apply;
mod archive;
mod cache;
mod github;
mod install;
mod owner;
mod pins;
mod platform;
mod plugin_toml;
mod repo;
mod status;
mod sums;
mod swap;
mod version;

pub mod failures;
pub mod log_events;

pub use apply::{
    PluginPin, PluginPlan, fetch_verified, install_plugins, install_server, plan_plugins,
    plugin_binary, refuse_downgrade,
};
pub use archive::{Entry, Format, unpack};
pub use cache::{RepoState, UpdateCache};
pub use github::{Latest, ReleaseClient, Source};
pub use install::{InstallKind, Probe, running_exe};
pub use pins::{rewrite_pins, write_atomic};
pub use platform::{TARGET, archive_name, binary_name};
pub use plugin_toml::{
    DiscoveryReport, SyncOutcome, discover_plugin_binaries, discover_plugin_binaries_detailed,
    render_synced_plugins_toml, set_plugin_enabled_in_toml, sha256_file, sync_plugins_in_toml,
};
pub use repo::Repo;
pub use status::{ProvidersBlock, ServerBlock, UpdatesStatus, rfc3339};
pub use sums::{SUMS_FILE, Sums};
pub use swap::{Replaced, cleanup_stale, replace_file};
pub use version::Version;

#[cfg(test)]
fn test_ctx() -> (timbre_kernel::Ctx, timbre_kernel::testing::Shared) {
    use std::sync::Arc;
    use timbre_kernel::{Ctx, Format, LogFilter, Logger, Registry, ThreadRuntime};
    let sink = timbre_kernel::testing::Shared::default();
    let filter = LogFilter::parse("debug").unwrap_or_default();
    let logger = Logger::new(
        filter,
        Format::Json,
        Box::new(sink.clone()),
        timbre_kernel::testing::fixed,
    );
    let kernel = Registry::new().finish(logger, Arc::new(ThreadRuntime::new()));
    (Ctx::root(&kernel), sink)
}
