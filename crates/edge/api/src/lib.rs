//! Native `/api/v1` wire primitives: typed DTOs, JSON response/error envelopes,
//! strict inbound JSON parsing, header-only credential extraction, denial
//! rendering, query parsing and kernel-to-wire conversions.

#![warn(missing_docs)]

pub mod auth;
pub mod convert;
pub mod envelope;
pub mod failures;
#[cfg(feature = "fuzzing")]
pub mod fuzzing;
pub mod model;
pub mod model_activity;
pub mod model_catalog;
pub mod model_diagnostics;
pub mod model_entities;
pub mod model_meta;
pub mod model_mixes;
pub mod model_provider_setup;
pub mod model_providers;
pub mod model_radio;
pub mod model_stream;
pub mod model_sync;
pub mod model_unified_search;
pub mod params;
pub mod time;

pub use serde_json;

use timbre_kernel::identity::Permission;

/// Permission required to access authenticated `/api/v1` endpoints.
pub const LISTEN: Permission = Permission::new("api.listen");

/// Native API protocol version advertised by `GET /api/v1/capabilities`.
pub const PROTOCOL_VERSION: &str = "v1";

/// Server version string advertised by `GET /api/v1/capabilities`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
