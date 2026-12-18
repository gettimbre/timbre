//! Strict URL, HTTP Content-Type, magic-byte MIME, byte-size, pixel-dimension,
//! aspect-ratio, and JPEG re-encoding validation for fetched cover art.

use crate::failures::CoverArtFailure;
use crate::log_events::IMAGE_REJECTED;
use timbre_edge_fetch::host_allowed;
use timbre_edge_image::{Limits, content_hash, decode, encode_jpeg, mime, resize};
use timbre_kernel::{Ctx, Fallible, log};

/// Minimum accepted compressed image length (rejects 1x1 pixels and stubs).
pub const MIN_IMAGE_BYTES: usize = 1024;
/// Maximum accepted compressed image length (10 MiB).
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Minimum accepted width or height in pixels.
pub const MIN_IMAGE_DIM: u32 = 200;
/// Maximum accepted source pixel edge before decoding.
pub const MAX_SOURCE_DIM: u32 = 8192;
/// Maximum long edge stored on disk after Lanczos3 resize.
pub const MAX_STORED_DIM: u32 = 1200;
/// Maximum URL length accepted from an upstream response.
const MAX_URL_LEN: usize = 2048;

const IMAGE_LIMITS: Limits = Limits {
    max_dimension: MAX_SOURCE_DIM,
    max_bytes: MAX_IMAGE_BYTES,
};

/// Sanitized, validated JPEG bytes ready for persistent disk storage.
#[derive(Clone, Debug)]
pub struct ValidatedImage {
    /// Re-encoded RGB8 JPEG bytes (metadata stripped, capped at `1200` px).
    pub bytes: Vec<u8>,
    /// Lowercase 32-hex `XXH3-128` content hash of `bytes`.
    pub hash: String,
    /// Stored image width in pixels.
    pub width: u32,
    /// Stored image height in pixels.
    pub height: u32,
}

/// Strictly validate an upstream artwork URL before fetching.
///
/// Rejects empty or oversized URLs, control characters, embedded credentials,
/// plain HTTP outside loopback test mode, and hosts not in `allowed_hosts`.
///
/// # Errors
/// Returns `coverart.invalid_url` if any check fails.
pub fn validate_image_url(
    raw: &str,
    allowed_hosts: &[String],
    allow_http: bool,
) -> Fallible<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_URL_LEN
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(CoverArtFailure::InvalidUrl(
            "URL is empty or contains control chars".to_owned(),
        )
        .boxed());
    }
    let rest = if let Some(after) = trimmed.strip_prefix("https://") {
        after
    } else if allow_http && let Some(after) = trimmed.strip_prefix("http://") {
        after
    } else {
        return Err(CoverArtFailure::InvalidUrl("URL must use https://".to_owned()).boxed());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(CoverArtFailure::InvalidUrl(
            "URL authority is empty or has userinfo".to_owned(),
        )
        .boxed());
    }
    let host = extract_host(authority)
        .ok_or_else(|| CoverArtFailure::InvalidUrl("URL host is malformed".to_owned()).boxed())?;
    if !host_allowed(host, allowed_hosts) {
        return Err(
            CoverArtFailure::InvalidUrl(format!("host `{host}` is not in allowlist")).boxed(),
        );
    }
    Ok(trimmed.to_owned())
}

fn extract_host(authority: &str) -> Option<&str> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        return (!addr.is_empty()).then_some(addr);
    }
    let host = authority.split_once(':').map_or(authority, |(h, _)| h);
    (!host.is_empty()).then_some(host)
}

/// Validate the HTTP `Content-Type` header when present.
///
/// Permits `image/jpeg`, `image/jpg`, `image/png`, `image/webp`, and
/// `application/octet-stream` (used by some archive CDN mirrors); rejects HTML,
/// JSON, SVG, GIF, and other non-cover types before inspecting bytes.
///
/// # Errors
/// Returns `coverart.image_rejected` for disallowed media types.
pub fn validate_content_type(content_type: Option<&str>) -> Fallible {
    let Some(raw) = content_type else {
        return Ok(());
    };
    let media = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media.is_empty() {
        return Ok(());
    }
    match media.as_str() {
        "image/jpeg" | "image/jpg" | "image/png" | "image/webp" | "application/octet-stream" => {
            Ok(())
        }
        _ => Err(
            CoverArtFailure::ImageRejected(format!("disallowed Content-Type `{media}`")).boxed(),
        ),
    }
}

/// Validate raw downloaded bytes (size, magic-byte MIME, pixel dimensions,
/// aspect ratio) and re-encode into a sanitized RGB8 JPEG capped at `1200` px.
///
/// # Errors
/// Returns `coverart.image_rejected` if any validation or decode step fails.
pub fn validate_and_encode_image(
    ctx: &Ctx,
    provider: &str,
    content_type: Option<&str>,
    raw_bytes: &[u8],
) -> Fallible<ValidatedImage> {
    check_raw_image(ctx, provider, content_type, raw_bytes)?;
    let decoded = decode(raw_bytes, IMAGE_LIMITS).map_err(|err| {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "decode_failed"
        );
        CoverArtFailure::ImageRejected(format!("decode failed: {err:?}")).boxed()
    })?;
    check_dimensions(ctx, provider, decoded.dimensions())?;
    let resized = resize(decoded, MAX_STORED_DIM, IMAGE_LIMITS)
        .map_err(|err| CoverArtFailure::ImageRejected(format!("resize failed: {err:?}")).boxed())?;
    let (out_w, out_h) = resized.dimensions();
    let jpeg = encode_jpeg(&resized).map_err(|err| {
        CoverArtFailure::ImageRejected(format!("jpeg encode failed: {err:?}")).boxed()
    })?;
    let hash = format!("{:032x}", content_hash(&jpeg));
    Ok(ValidatedImage {
        bytes: jpeg,
        hash,
        width: out_w,
        height: out_h,
    })
}

fn check_raw_image(
    ctx: &Ctx,
    provider: &str,
    content_type: Option<&str>,
    raw_bytes: &[u8],
) -> Fallible {
    if let Err(err) = validate_content_type(content_type) {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "content_type"
        );
        return Err(err);
    }
    if raw_bytes.len() < MIN_IMAGE_BYTES {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "too_small",
            bytes = u64::try_from(raw_bytes.len()).unwrap_or(u64::MAX)
        );
        return Err(CoverArtFailure::ImageRejected(
            "image payload is below minimum byte size".to_owned(),
        )
        .boxed());
    }
    if raw_bytes.len() > MAX_IMAGE_BYTES {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "too_large",
            bytes = u64::try_from(raw_bytes.len()).unwrap_or(u64::MAX)
        );
        return Err(CoverArtFailure::ImageRejected(
            "image payload exceeds 10 MiB limit".to_owned(),
        )
        .boxed());
    }
    if mime(raw_bytes).is_none() {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "unsupported_magic_bytes"
        );
        return Err(CoverArtFailure::ImageRejected(
            "magic bytes are not JPEG, PNG, or WebP".to_owned(),
        )
        .boxed());
    }
    Ok(())
}

fn check_dimensions(ctx: &Ctx, provider: &str, (w, h): (u32, u32)) -> Fallible {
    let short = w.min(h);
    let long = w.max(h);
    if short < MIN_IMAGE_DIM || long > MAX_SOURCE_DIM {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "dimensions_out_of_bounds",
            width = w,
            height = h
        );
        return Err(CoverArtFailure::ImageRejected(format!(
            "dimensions {w}x{h} outside {MIN_IMAGE_DIM}..={MAX_SOURCE_DIM}"
        ))
        .boxed());
    }
    if u64::from(long) > u64::from(short).saturating_mul(3) {
        log!(
            ctx,
            debug,
            IMAGE_REJECTED,
            provider = provider,
            reason = "aspect_ratio",
            width = w,
            height = h
        );
        return Err(
            CoverArtFailure::ImageRejected(format!("extreme aspect ratio {w}x{h}")).boxed(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_enforces_scheme_userinfo_and_allowlist() {
        let hosts = vec!["*.mzstatic.com".to_owned()];
        assert!(
            validate_image_url(
                "https://is1-ssl.mzstatic.com/image/thumb/x/600x600bb.jpg",
                &hosts,
                false
            )
            .is_ok()
        );
        assert!(
            validate_image_url(
                "http://is1-ssl.mzstatic.com/image/thumb/x/600x600bb.jpg",
                &hosts,
                false
            )
            .is_err()
        );
        assert!(
            validate_image_url(
                "https://user:pass@is1-ssl.mzstatic.com/x.jpg",
                &hosts,
                false
            )
            .is_err()
        );
        assert!(validate_image_url("https://evil.example/x.jpg", &hosts, false).is_err());
    }

    #[test]
    fn content_type_validation_rejects_html_and_svg() {
        assert!(validate_content_type(Some("image/jpeg; charset=binary")).is_ok());
        assert!(validate_content_type(Some("image/png")).is_ok());
        assert!(validate_content_type(Some("image/webp")).is_ok());
        assert!(validate_content_type(Some("application/octet-stream")).is_ok());
        assert!(validate_content_type(Some("text/html; charset=utf-8")).is_err());
        assert!(validate_content_type(Some("image/svg+xml")).is_err());
        assert!(validate_content_type(Some("image/gif")).is_err());
    }
}
