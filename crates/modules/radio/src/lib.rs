//! Internet radio: stored stations and one shared upstream per playing
//! station, relayed to every listener with ICY metadata stripped.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod auto;
mod config;
pub mod failures;
mod hub;
mod icy;
mod live;
pub mod log_events;
mod playlist;
mod service;
mod store;
mod upstream;

pub use config::RadioFetchPolicyOverride;

/// The production ICY and playlist parsers, for the fuzz harness.
#[cfg(feature = "fuzzing")]
pub mod fuzzing {
    /// Feed `parts` in order through one deinterleaver for
    /// `icy-metaint: interval`; returns the audio and the metadata blocks.
    pub fn deinterleave(interval: usize, parts: &[&[u8]]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut demux = crate::icy::IcyDemux::new(interval);
        let mut audio = Vec::new();
        let mut blocks = Vec::new();
        for part in parts {
            demux.feed(part, &mut audio, &mut blocks);
        }
        (audio, blocks)
    }

    /// The `StreamTitle` of one metadata block.
    pub fn stream_title(block: &[u8]) -> Option<String> {
        crate::icy::stream_title(block)
    }

    /// The stream URLs of a PLS or M3U body, `None` for an HLS playlist.
    pub fn playlist_streams(body: &[u8]) -> Option<Vec<String>> {
        match crate::playlist::parse(body) {
            crate::playlist::Parsed::Streams(streams) => Some(streams),
            crate::playlist::Parsed::Hls => None,
        }
    }

    /// Whether `text` is accepted as a station stream URL.
    pub fn is_stream_url(text: &str) -> bool {
        crate::playlist::is_stream_url(text)
    }

    /// Largest playlist body the module reads.
    pub const MAX_PLAYLIST_BYTES: usize = crate::playlist::MAX_PLAYLIST_BYTES;
}

use crate::auto::AutoRadioEngine;
use crate::config::Settings;
use crate::failures::RadioFailure;
use crate::hub::{Hub, Limits};
use crate::service::Service;
use std::sync::{Arc, OnceLock};
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::radio::{
    AutoRadio, NewStation, NowPlaying, Radio, RadioStream, Station, StationUpdate,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Permission, Port, Registry};

/// Permission to create, change and delete stations; administrators hold it.
pub const MANAGE: Permission = Permission::new("radio.manage");

#[derive(Default)]
struct RadioModule {
    service: OnceLock<Service>,
}

impl Port for RadioModule {}

impl RadioModule {
    fn service(&self) -> Fallible<&Service> {
        self.service
            .get()
            .ok_or_else(|| RadioFailure::NotConfigured.boxed())
    }
}

trait RadioState: Port {
    fn module(&self) -> &RadioModule;
}

impl RadioState for RadioModule {
    fn module(&self) -> &RadioModule {
        self
    }
}

fn configure(ctx: &Ctx) -> Fallible {
    let holder = ctx
        .ports()
        .get::<dyn RadioState>()
        .ok_or_else(|| RadioFailure::NotConfigured.boxed())?;
    let settings = Settings::load(ctx)?;
    let hub = Arc::new(Hub::new(Limits {
        active_stations: settings.max_active_stations,
        per_station: settings.max_listeners_per_station,
        total: settings.max_total_listeners,
        buffer_bytes: settings.buffer_bytes(),
        linger: settings.linger(),
    }));
    let _ = holder.module().service.set(Service { settings, hub });
    Ok(())
}

impl Radio for RadioModule {
    fn list(&self, ctx: &Ctx, page: PageRequest<'_>) -> Fallible<Page<Station>> {
        self.service()?.list(ctx, page)
    }

    fn get(&self, ctx: &Ctx, id: &str) -> Fallible<Station> {
        self.service()?.get(ctx, id)
    }

    fn create(&self, ctx: &Ctx, station: &NewStation<'_>) -> Fallible<Station> {
        self.service()?.create(ctx, station)
    }

    fn update(&self, ctx: &Ctx, id: &str, update: &StationUpdate<'_>) -> Fallible<Station> {
        self.service()?.update(ctx, id, update)
    }

    fn delete(&self, ctx: &Ctx, id: &str) -> Fallible {
        self.service()?.delete(ctx, id)
    }

    fn listen(&self, ctx: &Ctx, id: &str) -> BoxFuture<Fallible<RadioStream>> {
        match self.service() {
            Ok(service) => service.listen(ctx, id),
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }

    fn now_playing(&self, ctx: &Ctx, id: &str) -> Fallible<NowPlaying> {
        self.service()?.now_playing(ctx, id)
    }
}

/// Register the `Radio` port, the `radio.manage` permission, the
/// `radio_stations` table and `[radio]` validation.
///
/// # Errors
///
/// Returns a registration failure when a declaration conflicts with one
/// another module already made.
pub fn register(registry: &mut Registry) -> Fallible {
    let module = Arc::new(RadioModule::default());
    registry.config_check(configure);
    registry.provide::<dyn Radio>(module.clone())?;
    registry.provide::<dyn RadioState>(module)?;
    registry.provide::<dyn AutoRadio>(Arc::new(AutoRadioEngine::default()))?;
    registry.permission(MANAGE, "Create, change and delete internet radio stations")?;
    registry.migration("radio", 1, include_str!("schema.sql"))?;
    Ok(())
}
