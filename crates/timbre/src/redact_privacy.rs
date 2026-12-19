//! Privacy scrubber for `timbre bugreport` and `timbre logs`: removes search
//! queries, usernames, IP addresses, credentials, and local music filesystem
//! paths so exported bundles are safe to attach to public GitHub Issues.

use timbre_kernel::sanitize_single_line;

const PATH_MOUNT_PREFIXES: &[&str] = &["/mnt/", "/media/", "/Volumes/", "/run/media/"];
const HOME_PREFIXES: &[&str] = &["/home/", "/Users/"];
const JSON_REDACTED_KEYS: &[(&str, &str)] = &[
    ("query", "[redacted-query]"),
    ("q", "[redacted-query]"),
    ("search", "[redacted-query]"),
    ("user", "[user]"),
    ("username", "[user]"),
    ("actor", "[user]"),
    ("admin", "[user]"),
    ("client", "[ip]"),
    ("client_ip", "[ip]"),
    ("peer", "[ip]"),
    ("remote_addr", "[ip]"),
];

/// Scrub one line of diagnostic output or log text for public bug reports.
pub(crate) fn scrub_privacy(raw: &str, extra_roots: &[String]) -> String {
    let mut out = sanitize_single_line(raw);
    for root in extra_roots {
        let trimmed = root.trim_end_matches(['/', '\\']);
        if trimmed.len() >= 4 && out.contains(trimmed) {
            out = out.replace(trimmed, "[music-root]");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim_end_matches('/');
        if trimmed.len() >= 4 && out.contains(trimmed) {
            out = out.replace(trimmed, "~");
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim_end_matches(['/', '\\']);
        if trimmed.len() >= 4 && out.contains(trimmed) {
            out = out.replace(trimmed, "~");
        }
    }
    out = redact_query_strings(&out);
    out = redact_json_privacy_fields(&out);
    out = redact_kv_privacy_fields(&out);
    out = redact_home_prefixes(&out);
    out = redact_mount_paths(&out);
    out = redact_ipv4(&out);
    redact_ipv6(&out)
}

/// Strip URL / HTTP path query strings (`?...`) so search terms and query
/// parameters never leak into public reports.
fn redact_query_strings(input: &str) -> String {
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
            rest = tail.get(first_end..).unwrap_or("");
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

fn redact_home_prefixes(input: &str) -> String {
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

fn redact_mount_paths(input: &str) -> String {
    let mut result = input.to_owned();
    for &prefix in PATH_MOUNT_PREFIXES {
        let mut cursor = 0;
        while let Some(rel) = result.get(cursor..).and_then(|s| s.find(prefix)) {
            let start = cursor + rel;
            let rest = result.get(start..).unwrap_or("");
            let end_rel = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '}' | ']')
                })
                .unwrap_or(rest.len());
            let replacement = "[redacted-path]";
            result.replace_range(start..start + end_rel, replacement);
            cursor = start + replacement.len();
        }
    }
    result
}

/// Redact IPv4 literals (`a.b.c.d` where each octet is `0..=255`). Semver
/// strings (`0.1.13`) only have 3 dot-separated parts and are untouched.
fn redact_ipv4(input: &str) -> String {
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
fn redact_ipv6(input: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::scrub_privacy;

    #[test]
    fn privacy_scrub_removes_queries_users_ips_and_music_paths() {
        let sample = concat!(
            r#"{"event":"http.request","path":"/rest/search3.view?query=secret+artist&u=anuar&p=pw","#,
            r#""user":"anuar","username":"alice_admin","client":"192.168.1.42","peer":"2001:db8::99","#,
            r#""query":"private song name","file":"/mnt/nas/music/SecretAlbum/01.flac","#,
            r#""root":"/srv/private_flac/track.flac","home":"/home/anuar/Music/demo.mp3","ver":"0.1.13"}"#
        );
        let roots = vec!["/srv/private_flac".to_owned()];
        let cleaned = scrub_privacy(sample, &roots);

        for forbidden in [
            "secret+artist",
            "private song name",
            "anuar",
            "alice_admin",
            "192.168.1.42",
            "2001:db8::99",
            "/mnt/nas/music",
            "SecretAlbum",
            "/srv/private_flac",
        ] {
            assert!(
                !cleaned.contains(forbidden),
                "leaked `{forbidden}` in: {cleaned}"
            );
        }
        assert!(cleaned.contains("0.1.13"), "semver must remain: {cleaned}");
        assert!(cleaned.contains("?[redacted]"), "{cleaned}");
        assert!(cleaned.contains("[user]"), "{cleaned}");
        assert!(cleaned.contains("[ip]"), "{cleaned}");
        assert!(cleaned.contains("[music-root]"), "{cleaned}");
    }
}
