//! IPv4, IPv6, home directory, and mount path redaction helpers for [`crate::redact_privacy`].

pub(crate) const PATH_MOUNT_PREFIXES: &[&str] = &["/mnt/", "/media/", "/Volumes/", "/run/media/"];
pub(crate) const HOME_PREFIXES: &[&str] = &["/home/", "/Users/"];

pub(crate) fn redact_home_prefixes(input: &str) -> String {
    let mut result = input.to_owned();
    for &prefix in HOME_PREFIXES {
        let mut cursor = 0;
        while let Some(rel) = result.get(cursor..).and_then(|s| s.find(prefix)) {
            let start = cursor + rel;
            let user_start = start + prefix.len();
            let rest = result.get(user_start..).unwrap_or("");
            let user_len = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '.')
                .unwrap_or(rest.len());
            if user_len == 0 {
                cursor = user_start;
                continue;
            }
            let replacement = format!("{prefix}[user]");
            result.replace_range(start..user_start + user_len, &replacement);
            cursor = start + replacement.len();
        }
    }
    result
}

pub(crate) fn redact_mount_paths(input: &str, whole_string_path: bool) -> String {
    let mut result = input.to_owned();
    for &prefix in PATH_MOUNT_PREFIXES {
        let mut cursor = 0;
        while let Some(rel) = result.get(cursor..).and_then(|s| s.find(prefix)) {
            let start = cursor + rel;
            let rest = result.get(start..).unwrap_or("");
            let end_rel = if whole_string_path {
                rest.len()
            } else {
                rest.find(['"', '\'', ',', ';', ')', '}', ']'])
                    .unwrap_or(rest.len())
            };
            let replacement = "[redacted-path]";
            result.replace_range(start..start + end_rel, replacement);
            cursor = start + replacement.len();
        }
    }
    result
}

/// Redact IPv4 literals (`a.b.c.d` where each octet is `0..=255`). Semver
/// strings (`0.1.13`) only have 3 dot-separated parts and are untouched.
pub(crate) fn redact_ipv4(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = match_ipv4_at(input, i) {
            out.push_str("[ip]");
            i = end;
        } else if let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn match_ipv4_at(input: &str, start: usize) -> Option<usize> {
    if start > 0 {
        let prev = input.as_bytes().get(start - 1).copied()?;
        if prev.is_ascii_alphanumeric() || prev == b'.' || prev == b'_' {
            return None;
        }
    }
    let tail = input.get(start..)?;
    let mut idx = 0;
    for part in 0..4 {
        let seg_start = idx;
        while idx < tail.len()
            && tail.as_bytes().get(idx).is_some_and(u8::is_ascii_digit)
            && idx - seg_start < 4
        {
            idx += 1;
        }
        let seg = tail.get(seg_start..idx)?;
        if seg.is_empty() || seg.len() > 3 || seg.parse::<u8>().is_err() {
            return None;
        }
        if part < 3 {
            if tail.as_bytes().get(idx) != Some(&b'.') {
                return None;
            }
            idx += 1;
        }
    }
    if let Some(&next) = tail.as_bytes().get(idx)
        && (next.is_ascii_alphanumeric() || next == b'.' || next == b'_')
    {
        return None;
    }
    Some(start + idx)
}

/// Redact IPv6 literals containing `::` or at least 3 hex-colon groups (without
/// touching ISO timestamps `HH:MM:SS` because timestamps use only 2 colons).
pub(crate) fn redact_ipv6(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if let Some(end) = match_ipv6_at(input, i) {
            out.push_str("[ip]");
            i = end;
        } else if let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn match_ipv6_at(input: &str, start: usize) -> Option<usize> {
    if start > 0 {
        let prev = input.as_bytes().get(start - 1).copied()?;
        if prev.is_ascii_alphanumeric() || prev == b':' || prev == b'_' {
            return None;
        }
    }
    let tail = input.get(start..)?;
    let first = tail.as_bytes().first().copied()?;
    if !(first.is_ascii_hexdigit() || first == b':') {
        return None;
    }
    let len = tail
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit() || *b == b':')
        .count();
    let candidate = tail.get(..len)?;
    let colons = candidate.bytes().filter(|&b| b == b':').count();
    let has_double_colon = candidate.contains("::");
    if !(has_double_colon && colons >= 2 && len >= 3 || colons >= 3) {
        return None;
    }
    // Exclude Rust module paths like `a::b` (non-hex segments already stopped above;
    // ensure no pure-alpha non-hex token and require either digit or >=3 colons).
    if !candidate.bytes().any(|b| b.is_ascii_digit()) && !has_double_colon {
        return None;
    }
    Some(start + len)
}
