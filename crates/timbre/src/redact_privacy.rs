//! Privacy scrubber for `timbre bugreport` and `timbre logs`: removes search
//! queries, usernames, IP addresses, credentials, and local music filesystem
//! paths so exported bundles are safe to attach to public GitHub Issues.

use crate::redact_ip::{redact_home_prefixes, redact_ipv4, redact_ipv6, redact_mount_paths};
use crate::redact_json::{JsonValue, format_json, parse_json};
use timbre_kernel::sanitize_single_line;
const URL_KEYS: &[&str] = &[
    "path",
    "url",
    "uri",
    "href",
    "request_uri",
    "endpoint",
    "target",
];
const PATH_KEYS: &[&str] = &[
    "path",
    "file",
    "filepath",
    "file_path",
    "music_path",
    "track_path",
    "source_path",
    "library_path",
];
const MEDIA_EXTS: &[&str] = &[
    ".flac", ".mp3", ".ogg", ".opus", ".m4a", ".wav", ".aac", ".alac", ".wma", ".ape", ".wv",
    ".aiff", ".dsf", ".dff", ".lrc",
];
const JSON_REDACTED_KEYS: &[(&str, &str)] = &[
    ("query", "[redacted-query]"),
    ("q", "[redacted-query]"),
    ("search", "[redacted-query]"),
    ("user", "[user]"),
    ("username", "[user]"),
    ("actor", "[user]"),
    ("owner", "[user]"),
    ("admin", "[user]"),
    ("client", "[ip]"),
    ("client_ip", "[ip]"),
    ("peer", "[ip]"),
    ("remote_addr", "[ip]"),
];

/// Scrub one line of diagnostic output or log text for public bug reports.
pub(crate) fn scrub_privacy(raw: &str, extra_roots: &[String]) -> String {
    let single = sanitize_single_line(raw);
    let trimmed = single.trim();
    if trimmed.starts_with('{')
        && let Some(mut value) = parse_json(trimmed)
    {
        scrub_json_value(&mut value, None, extra_roots);
        return format_json(&value);
    }
    scrub_plain_text(&single, extra_roots)
}

fn scrub_json_value(value: &mut JsonValue, key: Option<&str>, extra_roots: &[String]) {
    match value {
        JsonValue::String(text) => {
            *text = scrub_json_string(key, text, extra_roots);
        }
        JsonValue::Array(items) => {
            for item in items {
                scrub_json_value(item, key, extra_roots);
            }
        }
        JsonValue::Object(entries) => {
            for (k, v) in entries {
                if let Some((_, replacement)) = JSON_REDACTED_KEYS.iter().find(|(rk, _)| rk == k)
                    && matches!(v, JsonValue::String(_))
                {
                    *v = JsonValue::String((*replacement).to_owned());
                    continue;
                }
                scrub_json_value(v, Some(k.as_str()), extra_roots);
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

fn scrub_json_string(key: Option<&str>, raw: &str, extra_roots: &[String]) -> String {
    let is_url_key = key.is_some_and(|k| URL_KEYS.contains(&k));
    let is_path_key = key.is_some_and(|k| PATH_KEYS.contains(&k));

    // Strip everything after `?` in URL / HTTP path fields (including spaces,
    // `%20`, `+`, and trailing parameters like `&u=...`).
    if is_url_key
        && let Some((base, _)) = raw.split_once('?')
        && (raw.starts_with('/')
            || raw.starts_with("http://")
            || raw.starts_with("https://")
            || raw.contains('='))
    {
        return format!("{base}?[redacted]");
    }

    if let Some(scrubbed_root) = scrub_exact_root_value(raw, extra_roots) {
        return scrubbed_root;
    }

    if is_path_key && is_local_media_path(raw, extra_roots) {
        return "[music-root]/[redacted-path]".to_owned();
    }

    let mut out = scrub_music_root_spans(raw, extra_roots, true);
    out = scrub_env_homes(&out);
    if out.contains('?') && (out.contains("/api/") || out.contains("/rest/") || out.contains("://"))
    {
        out = redact_query_strings(&out, true);
    }
    out = redact_query_strings(&out, false);
    out = redact_kv_privacy_fields(&out);
    out = redact_home_prefixes(&out);
    out = redact_mount_paths(&out, true);
    out = redact_ipv4(&out);
    redact_ipv6(&out)
}

fn scrub_plain_text(raw: &str, extra_roots: &[String]) -> String {
    let mut out = scrub_music_root_spans(raw, extra_roots, false);
    out = scrub_env_homes(&out);
    out = redact_query_strings(&out, false);
    out = redact_json_privacy_fields(&out);
    out = redact_kv_privacy_fields(&out);
    out = redact_home_prefixes(&out);
    out = redact_mount_paths(&out, false);
    out = redact_ipv4(&out);
    redact_ipv6(&out)
}

fn scrub_exact_root_value(raw: &str, extra_roots: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed == "[music-root]"
        || trimmed.starts_with("[music-root]/")
        || trimmed.starts_with("[music-root]\\")
    {
        return Some(if trimmed == "[music-root]" {
            "[music-root]".to_owned()
        } else {
            "[music-root]/[redacted-path]".to_owned()
        });
    }
    for root in extra_roots {
        let root_trim = root.trim_end_matches(['/', '\\']);
        if root_trim.len() < 4 {
            continue;
        }
        if trimmed == root_trim {
            return Some("[music-root]".to_owned());
        }
        if let Some(rest) = trimmed.strip_prefix(root_trim)
            && (rest.starts_with('/') || rest.starts_with('\\'))
        {
            return Some("[music-root]/[redacted-path]".to_owned());
        }
    }
    None
}

fn is_local_media_path(raw: &str, extra_roots: &[String]) -> bool {
    let lower = raw.to_ascii_lowercase();
    if raw.starts_with("/api/") || raw.starts_with("/rest/") {
        return false;
    }
    if raw.starts_with("[music-root]")
        || crate::redact_ip::PATH_MOUNT_PREFIXES
            .iter()
            .any(|p| raw.starts_with(p))
        || crate::redact_ip::HOME_PREFIXES
            .iter()
            .any(|p| raw.starts_with(p))
        || MEDIA_EXTS.iter().any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    extra_roots.iter().any(|root| {
        let trimmed = root.trim_end_matches(['/', '\\']);
        trimmed.len() >= 4 && raw.starts_with(trimmed)
    })
}

fn scrub_music_root_spans(input: &str, extra_roots: &[String], whole_string_path: bool) -> String {
    let mut out = input.to_owned();
    let mut prefixes: Vec<&str> = Vec::with_capacity(extra_roots.len() + 1);
    prefixes.push("[music-root]");
    for root in extra_roots {
        let trimmed = root.trim_end_matches(['/', '\\']);
        if trimmed.len() >= 4 {
            prefixes.push(trimmed);
        }
    }
    for prefix in prefixes {
        let mut cursor = 0;
        while let Some(rel) = out.get(cursor..).and_then(|s| s.find(prefix)) {
            let start = cursor + rel;
            let after = out.get(start + prefix.len()..).unwrap_or("");
            let has_child = after.starts_with('/') || after.starts_with('\\');
            if has_child {
                let end_rel = if whole_string_path {
                    after.len()
                } else {
                    after
                        .find(['"', '\'', ',', ';', ')', '}', ']'])
                        .unwrap_or(after.len())
                };
                let replacement = "[music-root]/[redacted-path]";
                out.replace_range(start..start + prefix.len() + end_rel, replacement);
                cursor = start + replacement.len();
            } else if prefix != "[music-root]" {
                let replacement = "[music-root]";
                out.replace_range(start..start + prefix.len(), replacement);
                cursor = start + replacement.len();
            } else {
                cursor = start + prefix.len();
            }
        }
    }
    out
}

fn scrub_env_homes(input: &str) -> String {
    let mut out = input.to_owned();
    for var in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(var) {
            let trimmed = home.trim_end_matches(['/', '\\']);
            if trimmed.len() >= 4 && out.contains(trimmed) {
                out = out.replace(trimmed, "~");
            }
        }
    }
    out
}

/// Strip URL / HTTP path query strings (`?...`) so search terms and query
/// parameters never leak into public reports.
fn redact_query_strings(input: &str, to_end: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('?') {
        let (before, after_q) = rest.split_at(pos);
        out.push_str(before);
        let tail = after_q.get(1..).unwrap_or("");
        let first_eq = tail.find('=');
        let first_end = tail.find(ends_url_token).unwrap_or(tail.len());
        if first_eq.is_some_and(|eq| eq > 0 && eq < first_end) {
            out.push_str("?[redacted]");
            if to_end {
                return out;
            }
            let end = tail
                .find(['"', '\'', '\\', '<', '>', ',', '}', ']', ')'])
                .unwrap_or(tail.len());
            rest = tail.get(end..).unwrap_or("");
        } else {
            out.push('?');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn ends_url_token(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '<' | '>' | ',' | '}' | ']' | ')')
}

/// Redact JSON string values for sensitive privacy keys such as `"user"`,
/// `"username"`, `"query"`, `"client"`, etc.
fn redact_json_privacy_fields(input: &str) -> String {
    let mut result = input.to_owned();
    for &(key, replacement) in JSON_REDACTED_KEYS {
        let needle = format!("\"{key}\"");
        let mut cursor = 0;
        while let Some(rel) = result.get(cursor..).and_then(|s| s.find(&needle)) {
            let key_end = cursor + rel + needle.len();
            let rest = result.get(key_end..).unwrap_or("");
            let trimmed = rest.trim_start_matches([' ', '\t']);
            let ws1 = rest.len() - trimmed.len();
            let Some(after_colon) = trimmed.strip_prefix(':') else {
                cursor = key_end;
                continue;
            };
            let trimmed2 = after_colon.trim_start_matches([' ', '\t']);
            let ws2 = after_colon.len() - trimmed2.len();
            if !trimmed2.starts_with('"') {
                cursor = key_end;
                continue;
            }
            let val_start = key_end + ws1 + 1 + ws2 + 1;
            let val_end = find_json_string_end(&result, val_start);
            result.replace_range(val_start..val_end, replacement);
            cursor = val_start + replacement.len();
        }
    }
    result
}

fn find_json_string_end(text: &str, start: usize) -> usize {
    let mut escaped = false;
    for (offset, ch) in text.get(start..).unwrap_or("").char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            return start + offset;
        }
    }
    text.len()
}

/// Redact `key=value` tokens such as `user=alice` or `query=foo`.
fn redact_kv_privacy_fields(input: &str) -> String {
    let mut result = input.to_owned();
    for &(key, replacement) in &[
        ("user=", "[user]"),
        ("username=", "[user]"),
        ("actor=", "[user]"),
        ("owner=", "[user]"),
        ("query=", "[redacted-query]"),
        ("client=", "[ip]"),
        ("peer=", "[ip]"),
    ] {
        let mut cursor = 0;
        while let Some(rel) = result.get(cursor..).and_then(|s| s.find(key)) {
            let start = cursor + rel;
            let boundary_ok = start == 0
                || result
                    .get(..start)
                    .and_then(|p| p.chars().next_back())
                    .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_');
            let val_start = start + key.len();
            if !boundary_ok {
                cursor = val_start;
                continue;
            }
            let rest = result.get(val_start..).unwrap_or("");
            if rest.starts_with('"') {
                let inner_start = val_start + 1;
                let inner_end = find_json_string_end(&result, inner_start);
                result.replace_range(inner_start..inner_end, replacement);
                cursor = inner_start + replacement.len();
            } else {
                let len = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | '}' | ']'))
                    .unwrap_or(rest.len());
                if len == 0 {
                    cursor = val_start;
                    continue;
                }
                result.replace_range(val_start..val_start + len, replacement);
                cursor = val_start + replacement.len();
            }
        }
    }
    result
}

#[cfg(test)]
#[path = "redact_privacy_tests.rs"]
mod tests;
