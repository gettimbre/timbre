//! Child-process SDK for out-of-process `timbre-provider-v1` music plugins.
//!
//! Call [`init`] at the very start of `main` to claim private stdio IPC pipes,
//! redirect accidental `stdout` writes onto `stderr`, and arm grandchild process
//! cleanup (`KILL_ON_JOB_CLOSE` on Windows, `PR_SET_PDEATHSIG` on Linux). Then
//! pass the returned [`IpcPipes`] and a [`ProviderHandler`] implementation to
//! [`run`].

#![warn(missing_docs)]

mod dispatch;
pub mod frame;
mod frame_io;
pub mod lyrics;
pub mod mixes;
pub mod protocol;
pub mod runtime;
pub mod setup;
pub mod sys;
pub mod writer;

pub use frame::{
    FLAG_END, Frame, FrameError, FrameHeader, FrameType, HEADER_LEN, HELLO_MAGIC,
    MAX_CONTROL_FRAME, MAX_DATA_FRAME, read_frame, write_frame,
};
pub use lyrics::{LyricLine, parse_lrc};
pub use protocol::{
    AccountContext, AuthKind, Capability, CredentialsUpdatedPayload, Delivery, GoAwayPayload,
    HostHello, PROTOCOL_VERSION, PluginError, PluginHello, Request,
};
pub use runtime::{ProviderHandler, RequestCtx, ResponseOutcome, StreamProducer, run, run_with_io};
pub use setup::{
    AuthHint, CaptureKind, ConfigFieldSpec, ConfigRequirement, RESERVED_CONFIG_KEYS,
    is_valid_config_key,
};
pub use sys::{IpcPipes, claim_ipc as init, spawn_child as spawn};
pub use writer::DataWriter;
