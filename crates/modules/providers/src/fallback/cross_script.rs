//! Strict cross-script fallback matching when a track's title matches closely
//! across two catalogs but the artist is written in different scripts (for
//! example Latin `Yakushimaru Etsuko` vs. Japanese `やくしまるえつこ`).

use super::latin::transliterate;
use super::matching::{dash_split, folded_words, title_words};
use timbre_kernel::providers::MatchMethod;

use super::matching::Verdict;

/// Tight duration tolerance required before accepting a cross-script artist.
const CROSS_SCRIPT_DURATION_SLACK_MS: u64 = 4_000;

/// Single-word titles too generic to identify one recording without matching
/// artist text.
const GENERIC_SINGLE_TITLES: &[&str] = &[
    "again",
    "alone",
    "blue",
    "bonus",
    "close",
    "cry",
    "demo",
    "die",
    "dream",
    "echo",
    "end",
    "fade",
    "fall",
    "fly",
    "go",
    "hello",
    "home",
    "interlude",
    "intro",
    "life",
    "light",
    "lost",
    "love",
    "music",
    "never",
    "night",
    "no",
    "open",
    "outro",
    "overture",
    "prelude",
    "rain",
    "rise",
    "run",
    "skit",
    "song",
    "sorry",
    "start",
    "stay",
    "stop",
    "theme",
    "time",
    "track",
    "two",
    "untitled",
    "wait",
    "yes",
    "zero",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArtistScript {
    Latin,
    NonLatin,
    MixedOrOther,
}

fn classify_script(text: &str) -> ArtistScript {
    let mut has_latin = false;
    let mut has_non_latin = false;
    for ch in text.chars() {
        if !ch.is_alphabetic() {
            continue;
        }
        if ch.is_ascii_alphabetic() || ('\u{00C0}'..='\u{024F}').contains(&ch) {
            has_latin = true;
        } else {
            has_non_latin = true;
        }
    }
    match (has_latin, has_non_latin) {
        (true, false) => ArtistScript::Latin,
        (false, true) => ArtistScript::NonLatin,
        _ => ArtistScript::MixedOrOther,
    }
}

fn opposite_scripts(a: ArtistScript, b: ArtistScript) -> bool {
    matches!(
        (a, b),
        (ArtistScript::Latin, ArtistScript::NonLatin)
            | (ArtistScript::NonLatin, ArtistScript::Latin)
    )
}

fn is_non_trivial_title(words: &[String]) -> bool {
    match words {
        [] => false,
        [single] => {
            if GENERIC_SINGLE_TITLES.contains(&single.as_str()) {
                return false;
            }
            let min_len = if classify_script(single) == ArtistScript::Latin {
                6
            } else {
                4
            };
            single.chars().count() >= min_len
        }
        _ => true,
    }
}

struct ScriptReading {
    title_key: String,
    title_words: Vec<String>,
    artist_script: ArtistScript,
}

fn script_readings(title: &str, artist: Option<&str>) -> Vec<ScriptReading> {
    let title_key = |text: &str| -> (Vec<String>, String) {
        let words = title_words(text);
        let key = words.iter().map(|word| transliterate(word, true)).collect();
        (words, key)
    };
    let artist_script = |text: &str| -> Option<ArtistScript> {
        let folded = folded_words(text).join(" ");
        (!folded.is_empty()).then(|| classify_script(&folded))
    };
    let mut out = Vec::with_capacity(2);
    let (words, key) = title_key(title);
    if !key.is_empty()
        && let Some(script) = artist.and_then(artist_script)
    {
        out.push(ScriptReading {
            title_key: key,
            title_words: words,
            artist_script: script,
        });
    }
    if let Some((head, tail)) = dash_split(title)
        && let Some(script) = artist_script(head)
    {
        let (words, key) = title_key(tail);
        if !key.is_empty() {
            out.push(ScriptReading {
                title_key: key,
                title_words: words,
                artist_script: script,
            });
        }
    }
    out
}

/// Match `source` and `candidate` when titles match strictly, durations agree
/// within `±4s`, and the artists use opposite scripts (Latin vs. non-Latin).
///
/// The caller must already have checked previews, ISRC, and `VARIANT_WORDS`.
pub(super) fn match_cross_script(
    source_title: &str,
    source_artist: Option<&str>,
    source_duration_ms: Option<u64>,
    candidate_title: &str,
    candidate_artist: &str,
    candidate_duration_ms: Option<u64>,
) -> Option<Verdict> {
    let (Some(src_ms), Some(cand_ms)) = (source_duration_ms, candidate_duration_ms) else {
        return None;
    };
    let diff = src_ms.abs_diff(cand_ms);
    if diff > CROSS_SCRIPT_DURATION_SLACK_MS {
        return None;
    }
    let offered = script_readings(candidate_title, Some(candidate_artist));
    for wanted in script_readings(source_title, source_artist) {
        if !is_non_trivial_title(&wanted.title_words) {
            continue;
        }
        for cand in &offered {
            if cand.title_key == wanted.title_key
                && opposite_scripts(wanted.artist_script, cand.artist_script)
            {
                let closeness = 80_u32.saturating_sub(u32::try_from(diff / 50).unwrap_or(u32::MAX));
                return Some(Verdict {
                    method: MatchMethod::Metadata,
                    score: 400_u32.saturating_add(closeness),
                });
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "cross_script_tests.rs"]
mod tests;
