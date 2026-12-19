//! Framed multiplexed stdio host and process supervisor for out-of-process
//! `timbre-provider-v1` music provider plugins.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod checksum;
pub mod credit;
pub mod failures;
mod failures_classify;
#[cfg(test)]
mod failures_tests;
pub mod frame;
#[cfg(feature = "fuzzing")]
pub mod fuzzing;
pub mod log_events;
pub mod ops;
mod ops_discovery;
mod ops_locate;
mod ops_meta;
mod ops_parse;
#[cfg(test)]
mod ops_parse_tests;
pub mod protocol;
pub mod rpc;
pub mod setup;
pub mod stderr;
pub mod supervisor;
pub mod transport;

pub use checksum::{Sha256Pin, verify_binary_sha256};
pub use credit::{
    CANCEL_GRACE_PERIOD, CreditTracker, DataAction, INITIAL_WINDOW, MAX_CONCURRENT_DATA_STREAMS,
    WINDOW_REFILL_THRESHOLD,
};
pub use failures::{PluginFailure, ProtocolViolation};
pub use frame::{
    FLAG_END, Frame, FrameHeader, FrameType, HEADER_LEN, HELLO_MAGIC, MAX_CONTROL_FRAME,
    MAX_DATA_FRAME, PROTOCOL_VERSION, decode_frame, decode_header, encode_frame, read_frame,
    write_frame,
};
pub use ops::{PluginCollectionPage, PluginSearchOutcome};
pub use ops_locate::{
    LocateHls, LocateHttp, LocateOutcome, LocateProxied, LocateTimed, UnavailableReason,
};
pub use ops_parse::{ArtUrlResolved, CompletedLink, TimedOpenHeader};
pub use protocol::{
    CredentialsUpdate, GoAwayPayload, HostHello, PluginCapability, PluginHello, WireAuthKind,
    WireDelivery,
};
pub use rpc::{CredentialsCallback, DataStream, ErrEnvelope, PluginAccount, ReqEnvelope};
pub use setup::{WireAuthHint, WireCaptureKind, WireConfigField, WireRequirement};
pub use stderr::{MAX_STDERR_LINE_BYTES, STDERR_RATE_LIMIT_PER_SEC, StderrRateLimiter};
pub use supervisor::{
    BoxAsyncRead, BoxAsyncWrite, ChildExit, ChildHandle, CommandLauncher, PluginClient,
    PluginConfig, PluginLauncher, PluginSupervisor, SpawnedPlugin, backoff_for_attempt,
};
pub use transport::{DisconnectReason, HandshakeParams, PluginTransport};
