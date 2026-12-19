//! Minimal pure-`std` RFC-8259 JSON parser and serializer used by the privacy
//! scrubber so structured log lines can be redacted field by field without
//! pulling external crates into the server binary.

use std::fmt::Write as _;

/// Parsed JSON value preserving object key order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

const MAX_DEPTH: usize = 64;

/// Parse a complete JSON document; returns `None` on malformed or deeply nested input.
pub(crate) fn parse_json(input: &str) -> Option<JsonValue> {
    let mut parser = Parser {
        input,
        pos: 0,
        depth: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    (parser.pos == parser.input.len()).then_some(value)
}

/// Serialize a [`JsonValue`] back to compact single-line JSON.
pub(crate) fn format_json(value: &JsonValue) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

fn write_value(out: &mut String, value: &JsonValue) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(raw) => out.push_str(raw),
        JsonValue::String(text) => write_string(out, text),
        JsonValue::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        JsonValue::Object(entries) => {
            out.push('{');
            for (idx, (key, val)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_string(out, key);
                out.push(':');
                write_value(out, val);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn rest(&self) -> &str {
        self.input.get(self.pos..).unwrap_or("")
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn consume(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn parse_value(&mut self) -> Option<JsonValue> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            '{' => self.parse_object(),
            '[' => self.parse_array(),
            '"' => self.parse_string().map(JsonValue::String),
            't' => self.consume_lit("true").then_some(JsonValue::Bool(true)),
            'f' => self.consume_lit("false").then_some(JsonValue::Bool(false)),
            'n' => self.consume_lit("null").then_some(JsonValue::Null),
            '-' | '0'..='9' => self.parse_number().map(JsonValue::Number),
            _ => None,
        }
    }

    fn consume_lit(&mut self, lit: &str) -> bool {
        if self.rest().starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_object(&mut self) -> Option<JsonValue> {
        if !self.consume('{') {
            return None;
        }
        self.depth += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.consume('}') {
            self.depth -= 1;
            return Some(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if !self.consume(':') {
                return None;
            }
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_ws();
            if self.consume('}') {
                self.depth -= 1;
                return Some(JsonValue::Object(entries));
            }
            if !self.consume(',') {
                return None;
            }
        }
    }

    fn parse_array(&mut self) -> Option<JsonValue> {
        if !self.consume('[') {
            return None;
        }
        self.depth += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.consume(']') {
            self.depth -= 1;
            return Some(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws();
            if self.consume(']') {
                self.depth -= 1;
                return Some(JsonValue::Array(items));
            }
            if !self.consume(',') {
                return None;
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if !self.consume('"') {
            return None;
        }
        let mut out = String::new();
        loop {
            let ch = self.bump()?;
            match ch {
                '"' => return Some(out),
                '\\' => {
                    let esc = self.bump()?;
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\x08'),
                        'f' => out.push('\x0c'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if !self.consume('\\') || !self.consume('u') {
                                    return None;
                                }
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return None;
                                }
                                let scalar = 0x1_0000
                                    + ((u32::from(code - 0xD800)) << 10)
                                    + u32::from(low - 0xDC00);
                                out.push(char::from_u32(scalar)?);
                            } else {
                                out.push(char::from_u32(u32::from(code))?);
                            }
                        }
                        _ => return None,
                    }
                }
                c if c.is_control() => return None,
                c => out.push(c),
            }
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let hex = self.rest().get(..4)?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_number(&mut self) -> Option<String> {
        let start = self.pos;
        let _ = self.consume('-');
        match self.peek()? {
            '0' => {
                self.pos += 1;
            }
            '1'..='9' => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.consume('.') {
            let digits_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == digits_start {
                return None;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.pos += 1;
            let _ = matches!(self.peek(), Some('+' | '-')) && self.bump().is_some();
            let digits_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == digits_start {
                return None;
            }
        }
        self.input.get(start..self.pos).map(str::to_owned)
    }
}
