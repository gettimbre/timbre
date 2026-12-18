//! JSON response builders, error envelopes, and strict inbound JSON decoding.

use crate::failures::{SERIALIZATION_FAILED, WireError};
use serde::de::{self, DeserializeOwned, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::marker::PhantomData;
use timbre_kernel::http::{Body, Request, Response};
use timbre_kernel::{Failure, FailureCode};

const CONTENT_TYPE_JSON: &[u8] = b"application/json; charset=utf-8";

/// Hard deserialization ceiling for codec and transcode target arrays.
pub const MAX_CODEC_ARRAY_LEN: usize = 64;
/// Hard deserialization ceiling for playlist and play-queue track/index arrays.
pub const MAX_TRACK_ARRAY_LEN: usize = 100_000;

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_secs: Option<u64>,
}

/// Build a `200 OK` JSON response with `Cache-Control: no-store`.
#[must_use]
pub fn json_ok<T: Serialize>(value: &T) -> Response {
    json_status(200, value, "no-store")
}

/// Build a `201 Created` JSON response with `Cache-Control: no-store`.
#[must_use]
pub fn json_created<T: Serialize>(value: &T) -> Response {
    json_status(201, value, "no-store")
}

/// Build a `200 OK` JSON response with `Cache-Control: no-cache` for public discovery.
#[must_use]
pub fn json_public<T: Serialize>(value: &T) -> Response {
    json_status(200, value, "no-cache")
}

/// Build a JSON response with explicit HTTP status and `Cache-Control` value.
///
/// On serialization error, answers `500` with `Cache-Control: no-store` and
/// [`SERIALIZATION_FAILED`] instead of returning the caller's status code.
#[must_use]
pub fn json_status<T: Serialize>(status: u16, value: &T, cache_control: &str) -> Response {
    let Ok(bytes) = serde_json::to_vec(value) else {
        return json_error(500, SERIALIZATION_FAILED, "Failed to encode JSON response.");
    };
    Response::new(status)
        .with_header("content-type", CONTENT_TYPE_JSON)
        .with_header("cache-control", cache_control.as_bytes())
        .with_header("x-content-type-options", b"nosniff")
        .with_body(Body::Bytes(bytes))
}

/// Build a `204 No Content` response with `Cache-Control: no-store`.
#[must_use]
pub fn no_content() -> Response {
    Response::new(204)
        .with_header("cache-control", b"no-store")
        .with_header("x-content-type-options", b"nosniff")
}

/// Render a typed error envelope `{ "error": { "code", "message" } }`.
#[must_use]
pub fn json_error(status: u16, code: FailureCode, message: &str) -> Response {
    error_response(status, code, message, None, None)
}

/// [`from_failure`] for a failure the client should retry after
/// `retry_after_secs`: the body carries `error.retry_after_secs` and the
/// response a `Retry-After` header.
#[must_use]
pub fn from_failure_retry(failure: &dyn Failure, retry_after_secs: u64) -> Response {
    error_response(
        failure.status(),
        failure.code(),
        failure.public_message(),
        failure.reason(),
        Some(retry_after_secs),
    )
    .with_header("retry-after", retry_after_secs.to_string().as_bytes())
}

fn error_response(
    status: u16,
    code: FailureCode,
    message: &str,
    reason: Option<&str>,
    retry_after_secs: Option<u64>,
) -> Response {
    let payload = ErrorEnvelope {
        error: ErrorBody {
            code: code.as_str(),
            message,
            reason,
            retry_after_secs,
        },
    };
    let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| {
        br#"{"error":{"code":"api.serialization_failed","message":"Failed to encode JSON response."}}"#
            .to_vec()
    });
    // HEAD drops the body, so code and reason also travel as headers.
    let mut resp = Response::new(status)
        .with_header("content-type", CONTENT_TYPE_JSON)
        .with_header("cache-control", b"no-store")
        .with_header("x-content-type-options", b"nosniff")
        .with_header("x-timbre-error-code", code.as_str().as_bytes());
    if let Some(reason) = reason {
        resp = resp.with_header("x-timbre-error-reason", reason.as_bytes());
    }
    resp.with_body(Body::Bytes(bytes))
}

/// Render any kernel [`Failure`] into the `/api/v1` JSON error envelope.
#[must_use]
pub fn from_failure(failure: &dyn Failure) -> Response {
    match failure.retry_after_secs() {
        Some(secs) => from_failure_retry(failure, secs),
        None => error_response(
            failure.status(),
            failure.code(),
            failure.public_message(),
            failure.reason(),
            None,
        ),
    }
}

/// Returns `true` when `content_type` has MIME head `application/json`.
#[must_use]
pub fn is_json_content_type(content_type: Option<&[u8]>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let head_len = raw
        .iter()
        .position(|byte| *byte == b';')
        .unwrap_or(raw.len());
    let Some(head) = raw.get(..head_len) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(head) else {
        return false;
    };
    text.trim().eq_ignore_ascii_case("application/json")
}

/// Validate `Content-Type` headers on `request`, rejecting duplicate headers
/// and non-`application/json` values. When `required` is `true`, an absent
/// `Content-Type` header is also rejected with `415`.
fn validate_content_type(request: &Request, required: bool) -> Result<(), WireError> {
    let mut values = request
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_slice());
    let Some(first) = values.next() else {
        return if required {
            Err(WireError::unsupported_media_type())
        } else {
            Ok(())
        };
    };
    if values.next().is_some() || !is_json_content_type(Some(first)) {
        return Err(WireError::unsupported_media_type());
    }
    Ok(())
}

/// Parse a required JSON request body, enforcing a single
/// `Content-Type: application/json` header.
///
/// # Errors
/// Returns `415 api.unsupported_media_type` when `Content-Type` is missing on
/// a non-empty body, duplicated, or not `application/json`, or `400
/// api.invalid_json` when the body is empty, malformed, exceeds array bounds,
/// or carries unknown fields.
pub fn parse_json_body<T: DeserializeOwned>(request: &Request) -> Result<T, WireError> {
    let bytes = request.body.as_bytes().unwrap_or(&[]);
    if bytes.is_empty() {
        validate_content_type(request, false)?;
        return Err(WireError::invalid_json("Request body must be valid JSON."));
    }
    validate_content_type(request, true)?;
    serde_json::from_slice(bytes)
        .map_err(|_| WireError::invalid_json("Request body is not valid JSON."))
}

/// Parse an optional JSON request body; an empty body yields `T::default()`.
/// Any present `Content-Type` header (including on an empty body) and any
/// non-empty body must carry a single `Content-Type: application/json`.
///
/// # Errors
/// Returns `415 api.unsupported_media_type` for a non-empty body without
/// `Content-Type: application/json`, a non-JSON `Content-Type`, or duplicate
/// `Content-Type` headers, or `400 api.invalid_json` on malformed JSON,
/// oversize arrays, or unknown fields.
pub fn parse_optional_json_body<T: DeserializeOwned + Default>(
    request: &Request,
) -> Result<T, WireError> {
    parse_optional_json_inner(request, false)
}

/// Parse an optional JSON request body on a state-changing `POST` endpoint.
///
/// When `request.from_trusted_proxy` is `true`, requires a single
/// `Content-Type: application/json` header even for an empty body so browsers
/// cannot trigger the mutation through a CORS-simple cross-site request behind
/// a forward-auth reverse proxy.
///
/// # Errors
/// Same as [`parse_optional_json_body`], plus `415 api.unsupported_media_type`
/// when `request.from_trusted_proxy` is `true` and `Content-Type` is absent.
pub fn parse_optional_json_mutation<T: DeserializeOwned + Default>(
    request: &Request,
) -> Result<T, WireError> {
    parse_optional_json_inner(request, request.from_trusted_proxy)
}

fn parse_optional_json_inner<T: DeserializeOwned + Default>(
    request: &Request,
    require_content_type: bool,
) -> Result<T, WireError> {
    let bytes = request.body.as_bytes().unwrap_or(&[]);
    validate_content_type(request, require_content_type || !bytes.is_empty())?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes)
        .map_err(|_| WireError::invalid_json("Request body is not valid JSON."))
}

/// Three-state JSON PATCH field distinguishing omitted (`Unchanged`),
/// explicit `null` (`Clear`), and a new value (`Set(T)`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PatchField<T> {
    /// Field was omitted from the JSON object; leave existing value untouched.
    #[default]
    Unchanged,
    /// Field was explicitly set to `null`; clear the existing value.
    Clear,
    /// Field was supplied with a new value.
    Set(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchField<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(|opt| match opt {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        })
    }
}

struct BoundedVecVisitor<T, const MAX: usize>(PhantomData<T>);

impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for BoundedVecVisitor<T, MAX> {
    type Value = Vec<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a JSON array of at most {MAX} items")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let initial = seq.size_hint().unwrap_or(0).min(MAX).min(1024);
        let mut out = Vec::with_capacity(initial);
        while let Some(item) = seq.next_element()? {
            if out.len() >= MAX {
                return Err(de::Error::custom("array exceeds maximum length"));
            }
            out.push(item);
        }
        Ok(out)
    }
}

struct OptBoundedVecVisitor<T, const MAX: usize>(PhantomData<T>);

impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for OptBoundedVecVisitor<T, MAX> {
    type Value = Option<Vec<T>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "null or a JSON array of at most {MAX} items")
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserialize_bounded_vec::<D, T, MAX>(deserializer).map(Some)
    }
}

/// Deserialize a JSON array bounded to at most `MAX` items, aborting before
/// allocating past `MAX`.
///
/// # Errors
/// Returns a serde deserialization error when the value is not a sequence or
/// contains more than `MAX` items.
pub fn deserialize_bounded_vec<'de, D, T, const MAX: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_seq(BoundedVecVisitor::<T, MAX>(PhantomData))
}

/// Deserialize an optional JSON array bounded to at most `MAX` items.
///
/// # Errors
/// Returns a serde deserialization error when a non-null value is not a
/// sequence or contains more than `MAX` items.
pub fn deserialize_opt_bounded_vec<'de, D, T, const MAX: usize>(
    deserializer: D,
) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserializer.deserialize_option(OptBoundedVecVisitor::<T, MAX>(PhantomData))
}

/// Deserialize an optional codec/target array capped at [`MAX_CODEC_ARRAY_LEN`].
///
/// # Errors
/// Returns a serde deserialization error when a non-null array exceeds
/// [`MAX_CODEC_ARRAY_LEN`] entries.
pub fn deserialize_codec_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    deserialize_opt_bounded_vec::<D, String, MAX_CODEC_ARRAY_LEN>(deserializer)
}

/// Deserialize a required track-id array capped at [`MAX_TRACK_ARRAY_LEN`].
///
/// # Errors
/// Returns a serde deserialization error when the array exceeds
/// [`MAX_TRACK_ARRAY_LEN`] entries.
pub fn deserialize_track_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    deserialize_bounded_vec::<D, String, MAX_TRACK_ARRAY_LEN>(deserializer)
}

/// Deserialize an optional track-id array capped at [`MAX_TRACK_ARRAY_LEN`].
///
/// # Errors
/// Returns a serde deserialization error when a non-null array exceeds
/// [`MAX_TRACK_ARRAY_LEN`] entries.
pub fn deserialize_opt_track_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    deserialize_opt_bounded_vec::<D, String, MAX_TRACK_ARRAY_LEN>(deserializer)
}

/// Deserialize an optional index array capped at [`MAX_TRACK_ARRAY_LEN`].
///
/// # Errors
/// Returns a serde deserialization error when a non-null array exceeds
/// [`MAX_TRACK_ARRAY_LEN`] entries.
pub fn deserialize_opt_index_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<usize>>, D::Error> {
    deserialize_opt_bounded_vec::<D, usize, MAX_TRACK_ARRAY_LEN>(deserializer)
}

#[cfg(test)]
mod tests;
