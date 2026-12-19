//! Minimal std-only JSON value parser so `timbre-providers` parses small
//! upstream responses (such as MusicBrainz ISRC lookups) without adding an
//! external JSON dependency to a module crate.

const MAX_JSON_DEPTH: u8 = 32;

/// Parsed JSON value subset needed for MusicBrainz metadata extraction.
pub(super) enum JsonVal {
    Null,
    Bool,
    Num,
    Str(String),
    Array(Vec<JsonVal>),
    Object(Vec<(String, JsonVal)>),
}

/// Parse a complete UTF-8 JSON document value.
pub(super) fn parse(bytes: &[u8]) -> Option<JsonVal> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut parser = JsonParser::new(text);
    parser.parse_value(0)
}

pub(super) fn field_str<'a>(fields: &'a [(String, JsonVal)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| match v {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        })
}

struct JsonParser<'a> {
    rest: &'a str,
}

impl<'a> JsonParser<'a> {
    const fn new(input: &'a str) -> Self {
        Self { rest: input }
    }

    fn skip_ws(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn take_prefix(&mut self, prefix: &str) -> bool {
        if let Some(tail) = self.rest.strip_prefix(prefix) {
            self.rest = tail;
            true
        } else {
            false
        }
    }

    fn parse_value(&mut self, depth: u8) -> Option<JsonVal> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.rest.chars().next()? {
            '{' => self.parse_object(depth + 1),
            '[' => self.parse_array(depth + 1),
            '"' => self.parse_string().map(JsonVal::Str),
            't' => self.take_prefix("true").then_some(JsonVal::Bool),
            'f' => self.take_prefix("false").then_some(JsonVal::Bool),
            'n' => self.take_prefix("null").then_some(JsonVal::Null),
            '-' | '0'..='9' => self.skip_number().then_some(JsonVal::Num),
            _ => None,
        }
    }

    fn parse_object(&mut self, depth: u8) -> Option<JsonVal> {
        if !self.take_prefix("{") {
            return None;
        }
        let mut fields = Vec::new();
        self.skip_ws();
        if self.take_prefix("}") {
            return Some(JsonVal::Object(fields));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if !self.take_prefix(":") {
                return None;
            }
            let val = self.parse_value(depth)?;
            fields.push((key, val));
            self.skip_ws();
            if self.take_prefix("}") {
                return Some(JsonVal::Object(fields));
            }
            if !self.take_prefix(",") {
                return None;
            }
        }
    }

    fn parse_array(&mut self, depth: u8) -> Option<JsonVal> {
        if !self.take_prefix("[") {
            return None;
        }
        let mut items = Vec::new();
        self.skip_ws();
        if self.take_prefix("]") {
            return Some(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            if self.take_prefix("]") {
                return Some(JsonVal::Array(items));
            }
            if !self.take_prefix(",") {
                return None;
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if !self.take_prefix("\"") {
            return None;
        }
        let mut out = String::new();
        loop {
            let mut chars = self.rest.chars();
            let ch = chars.next()?;
            self.rest = chars.as_str();
            match ch {
                '"' => return Some(out),
                '\\' => out.push(self.parse_escape()?),
                c if c.is_control() => return None,
                c => out.push(c),
            }
        }
    }

    fn parse_escape(&mut self) -> Option<char> {
        let mut chars = self.rest.chars();
        let esc = chars.next()?;
        self.rest = chars.as_str();
        match esc {
            '"' => Some('"'),
            '\\' => Some('\\'),
            '/' => Some('/'),
            'b' => Some('\u{0008}'),
            'f' => Some('\u{000C}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'u' => self.parse_unicode_escape(),
            _ => None,
        }
    }

    fn parse_unicode_escape(&mut self) -> Option<char> {
        let code = self.take_hex4()?;
        if (0xD800..=0xDBFF).contains(&code) {
            if !self.take_prefix("\\u") {
                return None;
            }
            let low = self.take_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&low) {
                return None;
            }
            let combined =
                0x1_0000 + ((u32::from(code) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
            char::from_u32(combined)
        } else {
            char::from_u32(u32::from(code))
        }
    }

    fn take_hex4(&mut self) -> Option<u16> {
        let hex = self.rest.get(..4)?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.rest = self.rest.get(4..)?;
        Some(val)
    }

    fn skip_number(&mut self) -> bool {
        let end = self
            .rest
            .find(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E'))
            .unwrap_or(self.rest.len());
        if end == 0 {
            return false;
        }
        self.rest = self.rest.get(end..).unwrap_or("");
        true
    }
}
