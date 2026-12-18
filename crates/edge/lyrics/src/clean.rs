//! Cleanup filters stripping `NetEase` Cloud Music service boilerplate, JSON
//! metadata lines, and Chinese/English credit headers without harming real lyrics.

use timbre_kernel::catalog::LyricLine;

/// Exact or substring boilerplate phrases used by `NetEase` for instrumentals
/// and uncollected lyrics.
const BOILERPLATE_EXACT: &[&str] = &[
    "纯音乐，请欣赏",
    "纯音乐,请欣赏",
    "纯音乐",
    "此歌曲为没有填词的纯音乐，请您欣赏",
    "此歌曲为没有填词的纯音乐,请您欣赏",
    "暂无歌词",
    "该歌曲暂无歌词",
];

/// Prefixes for `NetEase` contributor and platform attribution lines.
const BOILERPLATE_PREFIXES: &[&str] = &[
    "歌词贡献者",
    "翻译贡献者",
    "滚动歌词贡献者",
    "网易云音乐",
    "云音乐",
];

/// Credit field labels stripped only when immediately followed by `:` or fullwidth colon.
const CREDIT_LABELS: &[&str] = &[
    "作词",
    "作曲",
    "编曲",
    "制作人",
    "词",
    "曲",
    "词曲",
    "填词",
    "谱曲",
    "演唱",
    "歌手",
    "原唱",
    "翻唱",
    "混音",
    "母带",
    "母带工程",
    "母带处理",
    "录音",
    "录音室",
    "混音室",
    "监制",
    "统筹",
    "出品",
    "出品人",
    "发行",
    "发行方",
    "吉他",
    "电吉他",
    "木吉他",
    "贝斯",
    "鼓",
    "键盘",
    "钢琴",
    "弦乐",
    "和声",
    "合声",
    "和声编写",
    "配唱",
    "配唱制作人",
    "缩混",
    "人声编辑",
    "音频编辑",
    "企划",
    "推广",
    "文案",
    "封面",
    "鸣谢",
    "特别鸣谢",
    "版权",
    "op",
    "sp",
    "lyrics by",
    "composed by",
    "arranged by",
    "produced by",
];

/// Remove `NetEase` inline JSON metadata rows (`{"t":0,"c":[...]}`) prior to LRC
/// parsing so raw JSON never leaks into lyric lines.
#[must_use]
pub fn strip_netease_json_lines(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let trimmed = line.trim();
        if looks_like_netease_json(trimmed) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Remove `NetEase` credit headers, contributor notices, and instrumental
/// placeholders from parsed lyric lines.
pub fn filter_netease_lines(lines: &mut Vec<LyricLine>) {
    lines.retain(|line| !is_netease_metadata_text(&line.text));
}

/// Return `true` when `text` is a `NetEase` service notice or credit header line.
#[must_use]
pub fn is_netease_metadata_text(text: &str) -> bool {
    let trimmed = trim_cjk_ws(text);
    if trimmed.is_empty() {
        return false;
    }
    if looks_like_netease_json(trimmed) {
        return true;
    }
    if BOILERPLATE_EXACT.contains(&trimmed) {
        return true;
    }
    if BOILERPLATE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        return true;
    }
    if let Some((label, _rest)) = split_credit_colon(trimmed) {
        let clean_label = trim_cjk_ws(label);
        if CREDIT_LABELS
            .iter()
            .any(|known| clean_label.eq_ignore_ascii_case(known))
        {
            return true;
        }
    }
    false
}

fn looks_like_netease_json(trimmed: &str) -> bool {
    trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && (trimmed.contains("\"c\":[") || trimmed.contains("\"tx\":"))
}

fn split_credit_colon(text: &str) -> Option<(&str, &str)> {
    let ascii = text.find(':');
    let fullwidth = text.find('\u{ff1a}');
    let pos = match (ascii, fullwidth) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let head = text.get(..pos)?;
    let tail = text.get(pos..)?;
    Some((head, tail))
}

fn trim_cjk_ws(text: &str) -> &str {
    text.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{3000}' || ch == '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lrc::parse_synced_lrc;

    #[test]
    fn strips_json_credits_chinese_headers_and_preserves_japanese_lyrics() {
        let raw = concat!(
            "{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"竹内まりや\"}]}\n",
            "[00:00.000] 作词 : 竹内まりや\n",
            "[00:01.000] 作曲 : 竹内まりや\n",
            "[00:02.000] 编曲 : 山下達郎\n",
            "[00:15.20] 突然のキスや 熱いまなざしで\n",
            "[00:21.40] 恋のプログラムを 狂わせないでね\n",
            "[00:27.80] 出逢いと別れ 上手に打ち込んで\n",
            "[03:50.00] 歌词贡献者：tester\n",
        );
        let stripped = strip_netease_json_lines(raw);
        let mut lines = parse_synced_lrc(&stripped);
        filter_netease_lines(&mut lines);
        assert_eq!(lines.len(), 3);
        assert_eq!(&*lines[0].text, "突然のキスや 熱いまなざしで");
        assert_eq!(&*lines[1].text, "恋のプログラムを 狂わせないでね");
        assert_eq!(&*lines[2].text, "出逢いと別れ 上手に打ち込んで");
    }

    #[test]
    fn strips_instrumental_placeholder() {
        assert!(is_netease_metadata_text("纯音乐，请欣赏"));
        assert!(is_netease_metadata_text("混音：John Doe"));
        assert!(!is_netease_metadata_text("I'm just playing games"));
    }
}
