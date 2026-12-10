//! Minimal RFC-8259 JSON parser for /w/unit action specs and rustc diagnostics
//! (zero external crates).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const MAX_DEPTH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionSpec {
    pub kind: String,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub argv: Vec<String>,
}

impl ActionSpec {
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("read action spec {}: {e}", path.display()))?;
        let val = parse(&text).map_err(|e| format!("parse action spec {}: {e}", path.display()))?;
        let mut obj = match val {
            Value::Object(m) => m,
            _ => return Err(format!("action spec {} is not a JSON object", path.display())),
        };
        let kind = match obj.remove("kind") {
            Some(Value::Str(s)) => s,
            _ => String::new(),
        };
        let cwd = match obj.remove("cwd") {
            Some(Value::Str(s)) => s,
            _ => return Err(format!("action spec {} missing cwd", path.display())),
        };
        let mut env = BTreeMap::new();
        if let Some(Value::Object(map)) = obj.remove("env") {
            for (k, v) in map {
                if let Value::Str(s) = v {
                    env.insert(k, s);
                }
            }
        }
        let argv = match obj.remove("argv") {
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::Str(s) => out.push(s),
                        _ => return Err(format!("action spec {} non-string argv", path.display())),
                    }
                }
                out
            }
            _ => return Err(format!("action spec {} missing argv", path.display())),
        };
        if argv.is_empty() {
            return Err(format!("action spec {} has empty argv", path.display()));
        }
        Ok(ActionSpec { kind, cwd, env, argv })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RustcMessage {
    Diagnostic {
        level: String,
        rendered: Option<String>,
    },
    Artifact {
        emit: String,
    },
    Other,
}

/// Parse a rustc `--error-format=json` line (identified by a top-level
/// `"$message_type"` string field). Returns `None` for non-JSON lines or JSON
/// objects without `"$message_type"`.
pub fn parse_rustc_message(line: &str) -> Option<RustcMessage> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let Value::Object(mut obj) = parse(trimmed).ok()? else {
        return None;
    };
    let Some(Value::Str(msg_type)) = obj.remove("$message_type") else {
        return None;
    };
    match msg_type.as_str() {
        "diagnostic" => {
            let level = match obj.remove("level") {
                Some(Value::Str(s)) => s,
                _ => String::new(),
            };
            let rendered = match obj.remove("rendered") {
                Some(Value::Str(s)) => Some(s),
                _ => None,
            };
            Some(RustcMessage::Diagnostic { level, rendered })
        }
        "artifact" => {
            let emit = match obj.remove("emit") {
                Some(Value::Str(s)) => s,
                _ => String::new(),
            };
            Some(RustcMessage::Artifact { emit })
        }
        _ => Some(RustcMessage::Other),
    }
}

#[derive(Debug, Clone)]
enum Value {
    Null,
    Bool,
    Number,
    Str(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

fn parse(input: &str) -> Result<Value, String> {
    let mut p = Parser {
        bytes: input.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(format!("trailing data at byte {}", p.pos));
    }
    Ok(v)
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(Value::Str),
            Some(b't') => self.expect_lit(b"true", Value::Bool),
            Some(b'f') => self.expect_lit(b"false", Value::Bool),
            Some(b'n') => self.expect_lit(b"null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(c) => Err(format!("unexpected byte 0x{c:02x} at {}", self.pos)),
            None => Err("unexpected EOF".to_string()),
        }
    }

    fn expect_lit(&mut self, lit: &[u8], val: Value) -> Result<Value, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at {}", self.pos))
        }
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!("leading zero in number at {}", self.pos));
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at {}", self.pos)),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("expected digit after '.' at {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("expected digit in exponent at {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(Value::Number)
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        if self.depth >= MAX_DEPTH {
            return Err("JSON nesting depth exceeded".to_string());
        }
        self.depth += 1;
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        if self.depth >= MAX_DEPTH {
            return Err("JSON nesting depth exceeded".to_string());
        }
        self.depth += 1;
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected string key at {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(format!("expected ',' or '}}' at {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return Err(format!("unpaired high surrogate at {}", self.pos));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(format!("invalid low surrogate at {}", self.pos));
                            }
                            let cp = 0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(cp).ok_or("invalid codepoint")?);
                        } else {
                            out.push(char::from_u32(code as u32).ok_or("invalid codepoint")?);
                        }
                    }
                    _ => return Err(format!("invalid escape '\\{}'", esc as char)),
                }
            } else if b < 0x20 {
                return Err(format!("unescaped control byte 0x{b:02x} at {}", self.pos));
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] >= 0x20
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| format!("invalid utf-8 in string: {e}"))?;
                out.push_str(s);
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("short \\u escape".to_string());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid hex escape")?;
        self.pos += 4;
        u16::from_str_radix(s, 16).map_err(|_| format!("invalid hex {s}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_number_accepts_valid_rfc8259_numbers() {
        for valid in ["0", "-0", "42", "-123", "0.5", "-0.25", "1e10", "1E-10", "3.14e+2"] {
            assert!(parse(valid).is_ok(), "expected valid number: {valid}");
        }
    }

    #[test]
    fn parse_number_rejects_malformed_numbers() {
        for invalid in [
            "-", "--1", "01", "-01", "1.", ".5", "1e", "1e+", "1e-", "1.2.3", "1--2", "1e2e3", "+1",
        ] {
            assert!(parse(invalid).is_err(), "expected invalid number: {invalid}");
        }
    }

    #[test]
    fn parse_rustc_message_handles_embedded_rendered_key_and_surrogates() {
        let line = concat!(
            r#"{"$message_type":"diagnostic","level":"error","#,
            r#""rendered":"error: saw \"rendered\":\"decoy\" and \uD83D\uDE80\n","#,
            r#""message":"saw \"rendered\":\"decoy\" in source","#,
            r#""children":[{"level":"warning","message":"nested note"}]}"#,
        );
        assert_eq!(
            parse_rustc_message(line),
            Some(RustcMessage::Diagnostic {
                level: "error".to_string(),
                rendered: Some("error: saw \"rendered\":\"decoy\" and 🚀\n".to_string()),
            })
        );
    }

    #[test]
    fn parse_rustc_message_distinguishes_artifacts_and_plain_lines() {
        let artifact = r#"{"$message_type":"artifact","artifact":"/out/libfoo.rmeta","emit":"metadata"}"#;
        assert_eq!(
            parse_rustc_message(artifact),
            Some(RustcMessage::Artifact {
                emit: "metadata".to_string(),
            })
        );

        let diag_mentioning_artifact = r#"{"$message_type":"diagnostic","level":"warning","rendered":"note: \"$message_type\":\"artifact\" \"emit\":\"metadata\"\n"}"#;
        assert_eq!(
            parse_rustc_message(diag_mentioning_artifact),
            Some(RustcMessage::Diagnostic {
                level: "warning".to_string(),
                rendered: Some("note: \"$message_type\":\"artifact\" \"emit\":\"metadata\"\n".to_string()),
            })
        );

        assert_eq!(parse_rustc_message("plain stderr line"), None);
        assert_eq!(parse_rustc_message(r#"{"not_rustc": true}"#), None);
    }
}
