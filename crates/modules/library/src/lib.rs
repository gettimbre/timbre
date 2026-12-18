//! The scanned catalog, artwork, and filesystem tree.
#![warn(missing_docs)]

mod albums;
mod art;
mod catalog;
mod catalog_extra;
mod commands;
mod config;
mod credits;
mod digest;
mod enrich;
pub mod failures;
mod group;
mod imports;
mod jobs;
mod keys;
pub mod log_events;
mod lrc;
mod lyrics_enrich;
mod media;
mod scan;
mod search;
mod store;
mod sync;
mod sync_read;
mod tree;
mod views;

/// The production parser and canonical renderer used by the fuzz harness.
#[cfg(feature = "fuzzing")]
pub mod fuzzing {
    pub use crate::lrc::canonical_lrc;
    use timbre_kernel::catalog::LyricLine;

    /// Parse the production LRC representation.
    pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
        crate::lrc::parse_lrc(text)
    }
}

pub use config::{CoverArtOverride, LyricsResolverOverride};

use std::sync::{Arc, Mutex, OnceLock};
use timbre_kernel::artwork::{Artwork, ArtworkEnricher};
use timbre_kernel::catalog::{Catalog, ScanStatus};
use timbre_kernel::library_tree::LibraryTree;
use timbre_kernel::lyrics::LyricsEnricher;
use timbre_kernel::{Ctx, Fallible, Permission, Port, Registry};

const SCAN_PERMISSION: Permission = Permission::new("library.scan");
pub(crate) const READ_PERMISSION: Permission = Permission::new("library.read");

#[derive(Default)]
struct Library {
    scan: Mutex<ScanStatus>,
    art: art::ArtCache,
    enrich: enrich::Enricher,
    lyrics_enrich: lyrics_enrich::LyricsEnricherState,
    settings: OnceLock<Arc<config::Settings>>,
}

impl Library {
    /// Whether `ctx` may read the local library catalog, tree, artwork, and
    /// audio files.
    ///
    /// Open by default for single-user deployments. When
    /// `[library].require_permission = true`, non-CLI callers must carry
    /// `library.read` (admins receive every registered permission automatically).
    pub(crate) fn can_read(&self, ctx: &Ctx) -> bool {
        if self
            .settings
            .get()
            .is_none_or(|settings| !settings.require_permission)
        {
            return true;
        }
        if ctx.is_cli() {
            return true;
        }
        ctx.principal()
            .is_some_and(|actor| actor.has(READ_PERMISSION))
    }

    pub(crate) fn require_read(&self, ctx: &Ctx) -> Fallible {
        if self.can_read(ctx) {
            return Ok(());
        }
        ctx.deny_permission(READ_PERMISSION);
        Err(failures::LibraryFailure::Forbidden.boxed())
    }
}

impl Port for Library {}

/// The scan status of this module's one instance. The jobs and commands
/// are plain function pointers that cannot capture it, so the state
/// travels through the port registry like every other port; registering
/// the trait rather than the state keeps `Library` itself out of it.
trait LibraryState: Port {
    fn scan(&self) -> &Mutex<ScanStatus>;
    fn settings(&self) -> &OnceLock<Arc<config::Settings>>;
    fn enrich(&self) -> &enrich::Enricher;
}

impl LibraryState for Library {
    fn scan(&self) -> &Mutex<ScanStatus> {
        &self.scan
    }

    fn settings(&self) -> &OnceLock<Arc<config::Settings>> {
        &self.settings
    }

    fn enrich(&self) -> &enrich::Enricher {
        &self.enrich
    }
}

fn state(ctx: &Ctx) -> Fallible<Arc<dyn LibraryState>> {
    ctx.ports()
        .get::<dyn LibraryState>()
        .ok_or_else(|| failures::LibraryFailure::NotConfigured.boxed())
}

fn configure(ctx: &Ctx) -> Fallible {
    let library = state(ctx)?;
    let _ = library
        .settings()
        .set(Arc::new(config::Settings::load(ctx)?));
    Ok(())
}

fn settings(library: &dyn LibraryState) -> Fallible<&Arc<config::Settings>> {
    library
        .settings()
        .get()
        .ok_or_else(|| failures::LibraryFailure::NotConfigured.boxed())
}

/// Register the catalog, tree, artwork, migration, jobs, and commands.
///
/// # Errors
/// Returns a registration failure when a declaration conflicts.
pub fn register(registry: &mut Registry) -> Fallible {
    registry.config_check(configure);
    let library = Arc::new(Library::default());
    let enricher = Arc::new(enrich::LibraryEnricher(Arc::clone(&library)));
    let lyrics_enricher = Arc::new(lyrics_enrich::LibraryLyricsEnricher(Arc::clone(&library)));
    registry.provide::<dyn Catalog>(library.clone())?;
    registry.provide::<dyn Artwork>(library.clone())?;
    registry.provide::<dyn ArtworkEnricher>(enricher)?;
    registry.provide::<dyn LyricsEnricher>(lyrics_enricher)?;
    registry.provide::<dyn LibraryTree>(library.clone())?;
    registry.provide::<dyn LibraryState>(library)?;
    registry.migration("library", 1, include_str!("schema.sql"))?;
    registry.migration("library", 2, include_str!("sync.sql"))?;
    registry.migration("library", 3, include_str!("keys.sql"))?;
    registry.migration("library", 4, include_str!("enriched_art.sql"))?;
    registry.migration("library", 5, include_str!("enriched_lyrics.sql"))?;
    registry.permission(SCAN_PERMISSION, "Run a library scan")?;
    registry.permission(READ_PERMISSION, "Read and stream the local music library")?;
    registry.job(log_events::SCAN_RUN, jobs::scan)?;
    registry.job(log_events::WATCH, jobs::watch)?;
    registry.command(
        "scan",
        "Scan music roots (use --full to reread all tags).",
        commands::scan,
    )?;
    registry.command(
        "backfill artwork",
        "Enrich missing local library cover art from linked providers and public APIs (alias: backfill-artwork).",
        commands::backfill_artwork,
    )?;
    registry.command(
        "library explain",
        "Explain how one scanned path was indexed.",
        commands::explain,
    )
}
