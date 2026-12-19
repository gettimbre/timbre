//! Failure codes, protocol violation kinds, and typed failures for
//! `timbre-edge-plugin`.

use crate::failures_classify::{
    is_auth_expired_rpc, is_ip_blocked_rpc, is_pending, is_slow_down, shareable,
};
use std::fmt;
use timbre_kernel::{Failure, FailureCode};

/// Malformed frame, wire constraint violation, or credit window overrun.
pub const PROTOCOL_ERROR: FailureCode = FailureCode::new("plugin.protocol_error");
/// Plugin binary SHA-256 digest did not match the configured pin.
pub const CHECKSUM_MISMATCH: FailureCode = FailureCode::new("plugin.checksum_mismatch");
/// Plugin host configuration is invalid.
pub const INVALID_CONFIG: FailureCode = FailureCode::new("plugin.invalid_config");
/// Child plugin process could not be launched.
pub const SPAWN_FAILED: FailureCode = FailureCode::new("plugin.spawn_failed");
/// Initial `HELLO` handshake failed or timed out.
pub const HANDSHAKE_FAILED: FailureCode = FailureCode::new("plugin.handshake_failed");
/// RPC request or stream open exceeded its deadline.
pub const TIMEOUT: FailureCode = FailureCode::new("plugin.timeout");
/// In-flight RPC or data stream was cancelled by the host.
pub const CANCELLED: FailureCode = FailureCode::new("plugin.cancelled");
/// Concurrent `DATA` stream limit (32 streams / 8 MiB) was reached.
pub const BUSY: FailureCode = FailureCode::new("plugin.busy");
/// Plugin process is currently restarting or disconnected.
pub const UNAVAILABLE: FailureCode = FailureCode::new("plugin.unavailable");
/// Plugin crash-looped past the failure threshold and is halted.
pub const FAILED: FailureCode = FailureCode::new("plugin.failed");
/// Plugin returned a structured `ERR` frame for a request.
pub const RPC_ERROR: FailureCode = FailureCode::new("plugin.rpc_error");
/// Plugin reported that the requested item does not exist.
pub const NOT_FOUND: FailureCode = FailureCode::new("plugin.not_found");
/// Pipe or filesystem I/O failure talking to the plugin process.
pub const IO_ERROR: FailureCode = FailureCode::new("plugin.io_error");
/// A device flow is waiting for the user to confirm; poll again.
pub const AUTH_PENDING: FailureCode = FailureCode::new("plugin.auth_pending");
/// A device flow is polled too often; wait longer before the next poll.
pub const AUTH_SLOW_DOWN: FailureCode = FailureCode::new("plugin.auth_slow_down");
/// The plugin's upstream rejected its credential (`401` from the plugin):
/// the provider account must be linked again.
pub const RELINK_REQUIRED: FailureCode = FailureCode::new("plugin.relink_required");

/// Specific `timbre-provider-v1` wire or flow-control contract violation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProtocolViolation {
    /// Header carried an unassigned frame type byte.
    UnknownFrameType(u8),
    /// Header set flag bits outside `FLAG_END` (`0x01`).
    InvalidFlags(u8),
    /// Header `reserved` field was non-zero.
    NonZeroReserved(u16),
    /// Payload length exceeded `MAX_DATA_FRAME` (16 KiB) or `MAX_CONTROL_FRAME` (1 MiB).
    FrameTooLarge {
        /// Raw wire frame type byte.
        frame_type: u8,
        /// Declared payload byte length.
        len: u32,
        /// Permitted byte ceiling for this frame type.
        max: u32,
    },
    /// Stream identifier violated zero / odd / even parity rules for the frame type.
    InvalidStreamId {
        /// Raw wire frame type byte.
        frame_type: u8,
        /// Offending stream identifier.
        stream_id: u32,
    },
    /// Fixed-size frame payload had the wrong byte count or mismatched header `len`.
    InvalidPayloadLength {
        /// Raw wire frame type byte.
        frame_type: u8,
        /// Expected payload byte length.
        expected: usize,
        /// Observed payload byte length.
        actual: usize,
    },
    /// `WINDOW` frame carried a zero credit increment.
    ZeroWindowIncrement,
    /// `HELLO` payload did not start with the ASCII `TPV1` magic prefix.
    BadHelloMagic,
    /// JSON or UTF-8 frame payload failed validation.
    MalformedPayload,
    /// `HELLO` declared an unsupported protocol version.
    UnsupportedProtocol(u32),
    /// Plugin sent more `DATA` bytes than its granted per-stream credit window.
    WindowExceeded {
        /// Offending stream identifier.
        stream_id: u32,
        /// Incoming `DATA` payload size in bytes.
        attempted: usize,
        /// Remaining granted window in bytes before the frame arrived.
        remaining: u32,
    },
    /// Frame was not legal in the current stream or connection state.
    UnexpectedFrame {
        /// Raw wire frame type byte.
        frame_type: u8,
        /// Stream identifier on the unexpected frame.
        stream_id: u32,
    },
    /// Monotonic host stream identifier space is exhausted; a fresh process is needed.
    StreamIdExhausted,
    /// Plugin stopped reading `stdin` while host control frames kept queueing.
    ControlBacklog,
}

impl fmt::Display for ProtocolViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFrameType(ty) => write!(f, "unknown frame type 0x{ty:02x}"),
            Self::InvalidFlags(flags) => write!(f, "invalid frame flags 0x{flags:02x}"),
            Self::NonZeroReserved(res) => write!(f, "non-zero reserved field 0x{res:04x}"),
            Self::FrameTooLarge {
                frame_type,
                len,
                max,
            } => write!(
                f,
                "frame 0x{frame_type:02x} length {len} exceeds maximum {max}"
            ),
            Self::InvalidStreamId {
                frame_type,
                stream_id,
            } => write!(
                f,
                "invalid stream_id {stream_id} for frame 0x{frame_type:02x}"
            ),
            Self::InvalidPayloadLength {
                frame_type,
                expected,
                actual,
            } => write!(
                f,
                "frame 0x{frame_type:02x} payload length {actual}, expected {expected}"
            ),
            Self::ZeroWindowIncrement => f.write_str("WINDOW increment must be greater than zero"),
            Self::BadHelloMagic => f.write_str("HELLO payload missing TPV1 magic prefix"),
            Self::MalformedPayload => f.write_str("malformed frame payload"),
            Self::UnsupportedProtocol(v) => write!(f, "unsupported protocol version {v}"),
            Self::WindowExceeded {
                stream_id,
                attempted,
                remaining,
            } => write!(
                f,
                "stream {stream_id} DATA frame ({attempted} bytes) exceeded remaining window ({remaining} bytes)"
            ),
            Self::UnexpectedFrame {
                frame_type,
                stream_id,
            } => write!(
                f,
                "unexpected frame 0x{frame_type:02x} on stream {stream_id}"
            ),
            Self::StreamIdExhausted => f.write_str("host stream identifier space exhausted"),
            Self::ControlBacklog => f.write_str("plugin stopped reading host control frames"),
        }
    }
}

/// Typed failures raised by the plugin host, transport, and supervisor.
#[derive(Debug)]
pub enum PluginFailure {
    /// Fatal wire protocol or flow-control violation.
    ProtocolError {
        /// Machine-classified violation kind.
        violation: ProtocolViolation,
        /// Safe diagnostic detail for logs (never carries secrets).
        detail: String,
    },
    /// Plugin executable SHA-256 digest did not match configuration.
    ChecksumMismatch {
        /// Configured executable path.
        path: String,
        /// Expected lowercase hex digest.
        expected: String,
        /// Actual computed lowercase hex digest.
        actual: String,
    },
    /// Invalid host configuration value.
    InvalidConfig {
        /// Human-readable description of the invalid setting.
        reason: String,
    },
    /// Failed to spawn the plugin child process.
    SpawnFailed {
        /// Operating system or launcher diagnostic.
        reason: String,
    },
    /// Initial `HELLO` handshake failed or timed out.
    HandshakeFailed {
        /// Diagnostic explaining why the handshake was rejected.
        reason: String,
    },
    /// RPC or stream open timed out before its deadline.
    Timeout {
        /// Operation name that timed out.
        op: String,
        /// Deadline in milliseconds.
        deadline_ms: u64,
    },
    /// Stream or RPC was cancelled before completion.
    Cancelled {
        /// Stream identifier that was cancelled.
        stream_id: u32,
    },
    /// Plugin reached its maximum concurrent `DATA` stream ceiling (32 streams).
    Busy {
        /// Active data stream count.
        active: usize,
        /// Configured ceiling.
        max: usize,
    },
    /// Plugin transport is currently unavailable or restarting.
    Unavailable {
        /// Reason the transport is unavailable.
        reason: String,
    },
    /// Plugin exceeded crash limits and entered `ProviderHealth::Failed`.
    Failed {
        /// Diagnostic summarizing the failure state.
        reason: String,
    },
    /// Plugin returned a structured `ERR` response frame.
    RpcError {
        /// Remote provider error code (untrusted; logs only).
        remote_code: String,
        /// Sanitized HTTP status (`400..=599`).
        status: u16,
        /// Remote diagnostic message; reaches users only when `shareable` accepts it.
        message: String,
        /// Whether the plugin marked this failure retryable.
        retryable: bool,
    },
    /// Underlying pipe or file I/O failed.
    IoError {
        /// Diagnostic string from the I/O operation.
        reason: String,
    },
}

impl PluginFailure {
    /// Wrap this failure into a boxed kernel [`Failure`].
    pub(crate) fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }

    /// Build a boxed [`PluginFailure::ProtocolError`] from a violation.
    pub(crate) fn protocol(violation: ProtocolViolation) -> Box<dyn Failure> {
        let detail = violation.to_string();
        Self::ProtocolError { violation, detail }.boxed()
    }
}

impl Failure for PluginFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::ProtocolError { .. } => PROTOCOL_ERROR,
            Self::ChecksumMismatch { .. } => CHECKSUM_MISMATCH,
            Self::InvalidConfig { .. } => INVALID_CONFIG,
            Self::SpawnFailed { .. } => SPAWN_FAILED,
            Self::HandshakeFailed { .. } => HANDSHAKE_FAILED,
            Self::Timeout { .. } => TIMEOUT,
            Self::Cancelled { .. } => CANCELLED,
            Self::Busy { .. } => BUSY,
            Self::Unavailable { .. } => UNAVAILABLE,
            Self::Failed { .. } => FAILED,
            Self::RpcError { remote_code, .. } if remote_code == "not_found" => NOT_FOUND,
            Self::RpcError { remote_code, .. } if is_pending(remote_code) => AUTH_PENDING,
            Self::RpcError { remote_code, .. } if is_slow_down(remote_code) => AUTH_SLOW_DOWN,
            Self::RpcError { status: 401, .. } => RELINK_REQUIRED,
            Self::RpcError { .. } => RPC_ERROR,
            Self::IoError { .. } => IO_ERROR,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::ChecksumMismatch { .. } | Self::InvalidConfig { .. } => 500,
            Self::ProtocolError { .. }
            | Self::SpawnFailed { .. }
            | Self::HandshakeFailed { .. }
            | Self::IoError { .. } => 502,
            Self::Busy { .. } | Self::Unavailable { .. } | Self::Failed { .. } => 503,
            Self::Timeout { .. } => 504,
            Self::Cancelled { .. } => 499,
            // A client reads `401` as its own Timbre session ending.
            Self::RpcError {
                remote_code,
                status,
                ..
            } if is_pending(remote_code) || is_slow_down(remote_code) || *status == 401 => 409,
            Self::RpcError { status, .. } => {
                if (400..=599).contains(status) {
                    *status
                } else {
                    502
                }
            }
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::ChecksumMismatch { .. } | Self::InvalidConfig { .. } => {
                "The music provider plugin failed integrity verification."
            }
            Self::ProtocolError { .. }
            | Self::SpawnFailed { .. }
            | Self::HandshakeFailed { .. }
            | Self::IoError { .. } => "The music provider plugin encountered a transport error.",
            Self::Timeout { .. } => "The music provider did not respond in time.",
            Self::Cancelled { .. } => "The music provider request was cancelled.",
            Self::Busy { .. } => "The music provider has reached its concurrent stream limit.",
            Self::Unavailable { .. } => "The music provider is temporarily unavailable.",
            Self::Failed { .. } => {
                "The music provider is currently unavailable after repeated failures."
            }
            Self::RpcError {
                status, message, ..
            } if shareable(*status, message) => message,
            Self::RpcError {
                remote_code,
                message,
                ..
            } if is_ip_blocked_rpc(remote_code, message) => {
                "This music provider is temporarily rate-limited or blocking requests."
            }
            Self::RpcError {
                remote_code,
                message,
                ..
            } if is_auth_expired_rpc(remote_code, message) => {
                "This music provider's session expired; please sign in again."
            }
            Self::RpcError { .. } => "The music provider returned an error.",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::ChecksumMismatch { .. } | Self::InvalidConfig { .. } => {
                Some("plugin_integrity_error")
            }
            Self::ProtocolError { .. }
            | Self::SpawnFailed { .. }
            | Self::HandshakeFailed { .. }
            | Self::IoError { .. } => Some("plugin_transport_error"),
            Self::Timeout { .. } => Some("timeout"),
            Self::Cancelled { .. } => Some("cancelled"),
            Self::Busy { .. } => Some("provider_busy"),
            Self::Unavailable { .. } => Some("provider_unavailable"),
            Self::Failed { .. } => Some("provider_failed"),
            Self::RpcError { remote_code, .. } if remote_code == "not_found" => Some("not_found"),
            Self::RpcError { remote_code, .. } if is_pending(remote_code) => Some("auth_pending"),
            Self::RpcError { remote_code, .. } if is_slow_down(remote_code) => {
                Some("auth_slow_down")
            }
            Self::RpcError { remote_code, .. } if remote_code == "upstream.bot_check" => {
                Some("bot_check")
            }
            Self::RpcError { remote_code, .. } if remote_code == "upstream.cipher" => {
                Some("stream_ciphered")
            }
            Self::RpcError { status: 401, .. } => Some("relink_required"),
            Self::RpcError { status: 429, .. } => Some("rate_limited"),
            Self::RpcError {
                remote_code,
                message,
                ..
            } if is_ip_blocked_rpc(remote_code, message) => Some("ip_blocked"),
            Self::RpcError {
                remote_code,
                message,
                ..
            } if is_auth_expired_rpc(remote_code, message) => Some("auth_expired"),
            Self::RpcError {
                status: 403 | 451, ..
            } => Some("access_denied"),
            Self::RpcError {
                status: 404 | 410, ..
            } => Some("not_found"),
            Self::RpcError { status, .. } if *status >= 500 => Some("upstream_error"),
            Self::RpcError { .. } => Some("provider_error"),
        }
    }

    fn diagnostic_detail(&self) -> Option<String> {
        crate::failures_classify::diagnostic_detail(self)
    }
}
