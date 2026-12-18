//! Strict secret redaction for diagnostic ring-buffer entries, rolling log
//! files, and client crash reports.

use crate::log::redact_keys::is_secret_query_key;
use crate::secret::REDACTED;

const HEADER_NAMES: &[&str] = &[
    "x-timbre-key",
    "proxy-authorization",
    "authorization",
    "set-cookie",
    "cookie",
    "x-api-key",
    "x-auth-token",
];

const URL_SCHEMES: &[&str] = &[
    "https://",
    "http://",
    "wss://",
    "ws://",
    "socks5h://",
    "socks5://",
];

/// Truncate `input` to at most `max_bytes` on a valid UTF-8 character boundary.
#[must_use]
pub fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input.get(..end).unwrap_or("").to_owned()
}

/// Scrub secrets from free-form text (headers, bearer/basic tokens, URL
/// credentials and secret query parameters) while preserving newlines for
/// multi-line stacks.
#[must_use]
pub fn sanitize_text(input: &str) -> String {
    let step1 = scrub_headers(input);
    let step2 = scrub_auth_schemes(&step1);
    let step3 = scrub_url_userinfo(&step2);
    let step4 = scrub_query_secrets(&step3);
    strip_controls(&step4, true)
}

/// Scrub secrets and collapse line breaks into spaces for single-line log
/// fields and summaries.
#[must_use]
pub fn sanitize_single_line(input: &str) -> String {
    let scrubbed = sanitize_text(input);
    strip_controls(&scrubbed, false)
}

fn strip_controls(input: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\n' if keep_newlines => out.push('\n'),
            '\t' if keep_newlines => out.push('\t'),
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            other => out.push(other),
        }
    }
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

fn prev_byte_is_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || bytes.get(idx - 1).is_none_or(|b| !is_word_byte(*b))
}

fn scrub_headers(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = input.get(i..).unwrap_or("");
        let matched = if prev_byte_is_boundary(bytes, i) {
            HEADER_NAMES
                .iter()
                .copied()
                .find(|name| starts_with_ignore_ascii_case(rest, name))
        } else {
            None
        };
        if let Some(name) = matched {
            let after_name = i + name.len();
            let mut j = after_name;
            while bytes.get(j).is_some_and(|b| *b == b' ' || *b == b'\t') {
                j += 1;
            }
            if bytes.get(j).is_some_and(|b| *b == b':' || *b == b'=') {
                let sep = bytes.get(j).copied().unwrap_or(b':');
                j += 1;
                while bytes.get(j).is_some_and(|b| *b == b' ' || *b == b'\t') {
                    j += 1;
                }
                let is_cookie =
                    name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("set-cookie");
                let is_auth = name.eq_ignore_ascii_case("authorization")
                    || name.eq_ignore_ascii_case("proxy-authorization");
                let end = scan_header_value_end(bytes, j, sep, is_cookie, is_auth);
                out.push_str(input.get(i..j).unwrap_or(""));
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scan_header_value_end(
    bytes: &[u8],
    start: usize,
    sep: u8,
    is_cookie: bool,
    is_auth: bool,
) -> usize {
    let mut end = start;
    let mut seen_space_in_auth = false;
    while let Some(&b) = bytes.get(end) {
        if matches!(b, b'\r' | b'\n' | b'"' | b'\'' | b'}' | b']') {
            break;
        }
        if is_cookie {
            end += 1;
            continue;
        }
        if is_auth && b == b' ' && !seen_space_in_auth && end > start {
            seen_space_in_auth = true;
            end += 1;
            continue;
        }
        if matches!(b, b',' | b';' | b' ' | b'\t') || (sep == b'=' && b == b'&') {
            break;
        }
        end += 1;
    }
    end
}

fn scrub_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = input.get(i..).unwrap_or("");
        let scheme = if prev_byte_is_boundary(bytes, i) {
            ["Bearer ", "Basic "]
                .into_iter()
                .find(|s| starts_with_ignore_ascii_case(rest, s))
        } else {
            None
        };
        if let Some(scheme) = scheme {
            let mut j = i + scheme.len();
            while bytes.get(j).is_some_and(|b| *b == b' ' || *b == b'\t') {
                j += 1;
            }
            let mut end = j;
            while let Some(&b) = bytes.get(end) {
                if b.is_ascii_whitespace()
                    || matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b'}' | b']')
                {
                    break;
                }
                end += 1;
            }
            out.push_str(input.get(i..j).unwrap_or(""));
            if end > j {
                out.push_str(REDACTED);
                i = end;
            } else {
                i = j;
            }
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scrub_url_userinfo(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = input.get(i..).unwrap_or("");
        if let Some(scheme) = URL_SCHEMES
            .iter()
            .copied()
            .find(|s| starts_with_ignore_ascii_case(rest, s))
        {
            let auth_start = i + scheme.len();
            let mut scan = auth_start;
            let mut at_pos = None;
            while let Some(&b) = bytes.get(scan) {
                if matches!(
                    b,
                    b'/' | b'?' | b'#' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''
                ) {
                    break;
                }
                if b == b'@' {
                    at_pos = Some(scan);
                    break;
                }
                scan += 1;
            }
            if let Some(at) = at_pos {
                out.push_str(input.get(i..auth_start).unwrap_or(""));
                out.push_str(REDACTED);
                out.push('@');
                i = at + 1;
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scrub_query_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'?' || b == b'&' {
            out.push(char::from(b));
            i += 1;
            let key_start = i;
            while let Some(&c) = bytes.get(i) {
                if matches!(
                    c,
                    b'=' | b'&' | b'#' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''
                ) {
                    break;
                }
                i += 1;
            }
            let key = input.get(key_start..i).unwrap_or("");
            out.push_str(key);
            if bytes.get(i) == Some(&b'=') {
                out.push('=');
                i += 1;
                let val_start = i;
                while let Some(&c) = bytes.get(i) {
                    if matches!(
                        c,
                        b'&' | b'#'
                            | b' '
                            | b'\t'
                            | b'\r'
                            | b'\n'
                            | b'"'
                            | b'\''
                            | b')'
                            | b'}'
                            | b']'
                            | b','
                    ) {
                        break;
                    }
                    i += 1;
                }
                if is_secret_query_key(key) {
                    out.push_str(REDACTED);
                } else {
                    out.push_str(input.get(val_start..i).unwrap_or(""));
                }
            }
            continue;
        }
        let rest = input.get(i..).unwrap_or("");
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
