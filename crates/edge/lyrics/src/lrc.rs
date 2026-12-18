//! Standard and Enhanced LRC parsing and structural validation for external
//! lyrics enrichment.

use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::catalog::{LyricLine, Lyrics, WordCue};

/// Maximum timestamps accepted on one LRC line.
const MAX_MARKERS: usize = 64;
/// Maximum lines emitted from one LRC document.
const MAX_LINES: usize = 10_000;
/// Maximum total text bytes emitted from one LRC document.
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Minimum non-empty lines required for external synced or plain lyrics.
pub const MIN_VALID_LINES: usize = 3;
/// Maximum allowed timestamp overhang past track duration (15 seconds).
pub const MAX_TIMESTAMP_OVERFLOW_MS: u64 = 15_000;

/// Parse a timestamp like `mm:ss.xx`, `mm:ss.xxx`, `mm:ss.x`, `mm:ss`, or
/// `hh:mm:ss.xx` into milliseconds.
fn parse_timestamp(value: &str) -> Option<u64> {
    let (prefix, sec_part) = value.rsplit_once(':')?;
    let (hours, minutes) = prefix.split_once(':').unwrap_or(("0", prefix));
    let (seconds, fraction) = sec_part.split_once('.').unwrap_or((sec_part, "0"));
    let digits = |part: &str| {
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<u64>().ok())
            .flatten()
    };
    let millis = match fraction.len() {
        1 => digits(fraction)?.checked_mul(100)?,
        2 => digits(fraction)?.checked_mul(10)?,
        3 => digits(fraction)?,
        len if len > 3 => digits(fraction.get(..3)?)?,
        _ => return None,
    };
    let secs = digits(seconds)?;
    if secs >= 60 {
        return None;
    }
    digits(hours)?
        .checked_mul(60)?
        .checked_add(digits(minutes)?)?
        .checked_mul(60)?
        .checked_add(secs)?
        .checked_mul(1_000)?
        .checked_add(millis)
}

fn parse_marker(text: &str, open: char, close: char) -> Option<(u64, &str)> {
    let text = text.strip_prefix(open)?;
    // Cap bracket scanning so malformed inputs cannot force quadratic scans.
    let end = text
        .as_bytes()
        .iter()
        .take(32)
        .position(|&byte| char::from(byte) == close)?;
    Some((parse_timestamp(text.get(..end)?)?, text.get(end + 1..)?))
}

fn parse_header(text: &str) -> Option<(&str, &str)> {
    let (name, body) = text.strip_prefix('[')?.split_once(':')?;
    if !name.starts_with(|ch: char| ch.is_ascii_alphabetic())
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some((name, body.strip_suffix(']')?))
}

/// Extract the `[lang:...]` header value from an LRC document when present.
#[must_use]
pub fn lrc_language(text: &str) -> Option<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| {
            let (name, value) = parse_header(line.trim())?;
            let trimmed = value.trim();
            (name.eq_ignore_ascii_case("lang") && !trimmed.is_empty()).then(|| trimmed.to_owned())
        })
}

struct TimedGroup {
    starts: Vec<u64>,
    text: String,
}

fn collect_timed_groups(text: &str) -> (Vec<TimedGroup>, i64) {
    let mut groups: Vec<TimedGroup> = Vec::new();
    let mut offset: i64 = 0;

    for raw_line in text.lines() {
        let mut body = raw_line.trim();
        if body.is_empty() {
            continue;
        }
        if let Some((name, value)) = parse_header(body) {
            if name.eq_ignore_ascii_case("offset")
                && let Ok(parsed) = value.trim().parse::<i64>()
            {
                offset = parsed;
            }
            continue;
        }
        let mut starts = Vec::new();
        while let Some((start, tail)) = parse_marker(body, '[', ']') {
            if starts.len() < MAX_MARKERS {
                starts.push(start);
            }
            body = tail.trim_start();
        }
        if !starts.is_empty() {
            groups.push(TimedGroup {
                starts,
                text: body.to_owned(),
            });
        }
    }
    (groups, offset)
}

fn parse_enhanced_words(text: &str) -> (&str, Vec<(u64, &str)>) {
    let mut prefix = text;
    let mut previous = None;
    let mut words = Vec::new();
    for (at, _) in text.match_indices('<') {
        let Some(tail) = text.get(at..) else { continue };
        let Some((start, after)) = parse_marker(tail, '<', '>') else {
            continue;
        };
        if let Some((time, content)) = previous {
            let offset: usize = content;
            if let Some(part) = text.get(offset..at) {
                words.push((time, part));
            }
        } else if let Some(part) = text.get(..at) {
            prefix = part;
        }
        previous = Some((start, text.len() - after.len()));
    }
    if let Some((start, at)) = previous
        && let Some(part) = text.get(at..)
    {
        words.push((start, part));
    }
    (prefix, words)
}

/// Parse standard or Enhanced LRC text into sorted, timed [`LyricLine`]s.
///
/// Supports `[mm:ss.xx]`, `[mm:ss.xxx]`, `[mm:ss.x]`, `[mm:ss]`, multi-timestamp
/// lines (`[00:10.00][01:20.00]Chorus`), `[offset:ms]` headers, and inline
/// `<mm:ss.xx>` word cues. Returns an empty vector when the text contains no
/// valid timestamps.
#[must_use]
pub fn parse_synced_lrc(text: &str) -> Vec<LyricLine> {
    let text = text.trim_start_matches('\u{feff}');
    let (groups, offset) = collect_timed_groups(text);
    if groups.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut bytes = 0_usize;

    for TimedGroup { starts, text } in groups {
        let Some(&base) = starts.first() else {
            continue;
        };
        let (prefix, words) = parse_enhanced_words(text.trim_end());
        let mut combined = prefix.to_owned();
        for &(_, word) in &words {
            combined.push_str(word);
        }
        let shared_text: Arc<str> = Arc::from(combined);
        let mut cues: Vec<(u64, Arc<str>)> =
            Vec::with_capacity(words.len() + usize::from(!words.is_empty() && !prefix.is_empty()));
        if !words.is_empty() && !prefix.is_empty() {
            cues.push((base, Arc::from(prefix)));
        }
        cues.extend(words.iter().map(|&(at, word)| (at, Arc::from(word))));

        for start in starts {
            if lines.len() >= MAX_LINES || bytes >= MAX_BYTES {
                break;
            }
            bytes = bytes.saturating_add(shared_text.len());
            let move_time = |word: u64| {
                let shifted =
                    i128::from(word) + i128::from(start) - i128::from(base) + i128::from(offset);
                Duration::from_millis(
                    u64::try_from(shifted.clamp(0, i128::from(u64::MAX))).unwrap_or_default(),
                )
            };
            lines.push(LyricLine {
                start: Some(Duration::from_millis(start.saturating_add_signed(offset))),
                text: Arc::clone(&shared_text),
                words: cues
                    .iter()
                    .map(|(at, word)| WordCue {
                        start: move_time(*at),
                        text: Arc::clone(word),
                    })
                    .collect(),
            });
        }
    }
    lines.sort_by_key(|line| line.start);
    lines
}

/// Parse unsynced plain lyrics text into untimed [`LyricLine`]s.
#[must_use]
pub fn parse_plain_lyrics(text: &str) -> Vec<LyricLine> {
    let mut bytes = 0_usize;
    let mut out = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if out.len() >= MAX_LINES || bytes >= MAX_BYTES {
            break;
        }
        bytes = bytes.saturating_add(trimmed.len());
        out.push(LyricLine {
            start: None,
            text: Arc::from(trimmed),
            words: Vec::new(),
        });
    }
    out
}

/// Validate external synced lyric lines against minimum line count and track
/// duration bounds (`timestamp <= duration + 15s`).
#[must_use]
pub fn validate_synced_lines(lines: &[LyricLine], duration_ms: Option<u64>) -> bool {
    let mut non_empty = 0_usize;
    let max_allowed_ms = duration_ms
        .filter(|&dur| dur > 0)
        .map(|dur| dur.saturating_add(MAX_TIMESTAMP_OVERFLOW_MS));

    for line in lines {
        let Some(start) = line.start else {
            continue;
        };
        if let Some(cap_ms) = max_allowed_ms {
            let start_ms = u64::try_from(start.as_millis()).unwrap_or(u64::MAX);
            if start_ms > cap_ms {
                return false;
            }
        }
        if !line.text.trim().is_empty() {
            non_empty = non_empty.saturating_add(1);
        }
    }
    non_empty >= MIN_VALID_LINES
}

/// Validate external plain lyric lines against the minimum non-empty line floor.
#[must_use]
pub fn validate_plain_lines(lines: &[LyricLine]) -> bool {
    let non_empty = lines
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .count();
    non_empty >= MIN_VALID_LINES
}

/// Build a validated synced [`Lyrics`] value from raw LRC text.
#[must_use]
pub fn build_synced_lyrics(raw_lrc: &str, duration_ms: Option<u64>) -> Option<Lyrics> {
    let lines = parse_synced_lrc(raw_lrc);
    if !validate_synced_lines(&lines, duration_ms) {
        return None;
    }
    Some(Lyrics {
        language: lrc_language(raw_lrc),
        description: None,
        synced: true,
        lines,
    })
}

/// Build a validated plain [`Lyrics`] value from raw plain text.
#[must_use]
pub fn build_plain_lyrics(raw_plain: &str) -> Option<Lyrics> {
    let lines = parse_plain_lyrics(raw_plain);
    if !validate_plain_lines(&lines) {
        return None;
    }
    Some(Lyrics {
        language: None,
        description: None,
        synced: false,
        lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_centiseconds_milliseconds_multi_timestamps_and_offset() {
        let raw = "\u{feff}[lang:en]\n[offset:100]\n[00:01.25]First line\n[00:05.125][00:20.50]Chorus line\n[00:10.00]Middle line\n";
        let lines = parse_synced_lrc(raw);
        assert_eq!(lrc_language(raw).as_deref(), Some("en"));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].start, Some(Duration::from_millis(1_350)));
        assert_eq!(&*lines[0].text, "First line");
        assert_eq!(lines[1].start, Some(Duration::from_millis(5_225)));
        assert_eq!(&*lines[1].text, "Chorus line");
        assert_eq!(lines[2].start, Some(Duration::from_millis(10_100)));
        assert_eq!(&*lines[2].text, "Middle line");
        assert_eq!(lines[3].start, Some(Duration::from_millis(20_600)));
        assert_eq!(&*lines[3].text, "Chorus line");
        assert!(validate_synced_lines(&lines, Some(30_000)));
    }

    #[test]
    fn rejects_short_and_out_of_duration_synced_lrc() {
        let short = "[00:01.00]One\n[00:02.00]Two\n";
        assert!(build_synced_lyrics(short, Some(60_000)).is_none());

        let overrun = "[00:10.00]Line one\n[00:20.00]Line two\n[03:30.00]Way past end\n";
        assert!(build_synced_lyrics(overrun, Some(180_000)).is_none());
        // Within +15s tolerance is accepted.
        let within = "[00:10.00]Line one\n[00:20.00]Line two\n[03:14.00]Near end\n";
        assert!(build_synced_lyrics(within, Some(180_000)).is_some());
    }
}
