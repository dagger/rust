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
        Self::parse_str(&text).map_err(|e| format!("action spec {}: {e}", path.display()))
    }

    fn parse_str(text: &str) -> Result<Self, String> {
        let mut p = Parser::new(text);
        p.skip_ws();
        if p.peek() != Some(b'{') {
            return Err("expected JSON object".to_string());
        }

        let mut kind = String::new();
        let mut cwd = None;
        let mut env = BTreeMap::new();
        let mut argv = None;

        p.for_each_object_entry(|p, key| {
            match key {
                "kind" => kind = p.parse_opt_string()?.unwrap_or_default(),
                "cwd" => cwd = p.parse_opt_string()?,
                "env" => {
                    p.skip_ws();
                    if p.peek() == Some(b'{') {
                        env = p.parse_string_map()?;
                    } else {
                        p.skip_value()?;
                        env.clear();
                    }
                }
                "argv" => {
                    p.skip_ws();
                    if p.peek() == Some(b'[') {
                        argv = Some(p.parse_string_array()?);
                    } else {
                        p.skip_value()?;
                        argv = None;
                    }
                }
                _ => p.skip_value()?,
            }
            Ok(())
        })?;
        p.finish()?;

        let cwd = cwd.ok_or_else(|| "missing cwd".to_string())?;
        let argv = argv.ok_or_else(|| "missing argv".to_string())?;
        if argv.is_empty() {
            return Err("empty argv".to_string());
        }
        Ok(Self { kind, cwd, env, argv })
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

pub fn parse_rustc_message(line: &str) -> Option<RustcMessage> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let mut p = Parser::new(trimmed);
    let (mut msg_type, mut level, mut rendered, mut emit) = (None, None, None, None);

    p.for_each_object_entry(|p, key| {
        match key {
            "$message_type" => msg_type = p.parse_opt_string()?,
            "level" => level = p.parse_opt_string()?,
            "rendered" => rendered = p.parse_opt_string()?,
            "emit" => emit = p.parse_opt_string()?,
            _ => p.skip_value()?,
        }
        Ok(())
    })
    .ok()?;
    p.finish().ok()?;

    match msg_type.as_deref()? {
        "diagnostic" => Some(RustcMessage::Diagnostic {
            level: level.unwrap_or_default(),
            rendered,
        }),
        "artifact" => Some(RustcMessage::Artifact {
            emit: emit.unwrap_or_default(),
        }),
        _ => Some(RustcMessage::Other),
    }
}

pub(crate) fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(input: &'a str) -> Self {
        Self { bytes: input.as_bytes(), pos: 0, depth: 0 }
    }

    pub(crate) fn finish(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing data at byte {}", self.pos));
        }
        Ok(())
    }

    pub(crate) fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn delimited(
        &mut self,
        close: u8,
        mut item: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.depth >= MAX_DEPTH {
            return Err("JSON nesting depth exceeded".to_string());
        }
        self.depth += 1;
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(close) {
            self.pos += 1;
            self.depth -= 1;
            return Ok(());
        }
        loop {
            item(self)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(c) if c == close => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(());
                }
                _ => return Err(format!("expected ',' or '{}' at {}", close as char, self.pos)),
            }
        }
    }

    fn read_object_key(&mut self, buf: Option<&mut String>) -> Result<(), String> {
        self.skip_ws();
        if self.peek() != Some(b'"') {
            return Err(format!("expected string key at {}", self.pos));
        }
        self.read_string(buf)?;
        self.skip_ws();
        if self.peek() != Some(b':') {
            return Err(format!("expected ':' at {}", self.pos));
        }
        self.pos += 1;
        Ok(())
    }

    pub(crate) fn for_each_object_entry(
        &mut self,
        mut on_entry: impl FnMut(&mut Self, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut key = String::new();
        self.delimited(b'}', |p| {
            key.clear();
            p.read_object_key(Some(&mut key))?;
            on_entry(p, &key)
        })
    }

    pub(crate) fn parse_opt_string(&mut self) -> Result<Option<String>, String> {
        self.skip_ws();
        if self.peek() == Some(b'"') {
            self.parse_string().map(Some)
        } else {
            self.skip_value()?;
            Ok(None)
        }
    }

    pub(crate) fn parse_bool(&mut self) -> Result<bool, String> {
        self.skip_ws();
        match self.peek() {
            Some(b't') => {
                self.skip_lit(b"true")?;
                Ok(true)
            }
            Some(b'f') => {
                self.skip_lit(b"false")?;
                Ok(false)
            }
            _ => Err(format!("expected boolean at {}", self.pos)),
        }
    }

    fn parse_string_map(&mut self) -> Result<BTreeMap<String, String>, String> {
        let mut map = BTreeMap::new();
        self.for_each_object_entry(|p, key| {
            if let Some(val) = p.parse_opt_string()? {
                map.insert(key.to_string(), val);
            }
            Ok(())
        })?;
        Ok(map)
    }

    pub(crate) fn parse_string_array(&mut self) -> Result<Vec<String>, String> {
        let mut items = Vec::new();
        self.delimited(b']', |p| {
            p.skip_ws();
            if p.peek() != Some(b'"') {
                return Err(format!("non-string array element at {}", p.pos));
            }
            items.push(p.parse_string()?);
            Ok(())
        })?;
        Ok(items)
    }

    pub(crate) fn skip_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.delimited(b'}', |p| {
                p.read_object_key(None)?;
                p.skip_value()
            }),
            Some(b'[') => self.delimited(b']', Self::skip_value),
            Some(b'"') => self.read_string(None),
            Some(b't') => self.skip_lit(b"true"),
            Some(b'f') => self.skip_lit(b"false"),
            Some(b'n') => self.skip_lit(b"null"),
            Some(b'-' | b'0'..=b'9') => self.skip_number(),
            Some(c) => Err(format!("unexpected byte 0x{c:02x} at {}", self.pos)),
            None => Err("unexpected EOF".to_string()),
        }
    }

    fn skip_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid literal at {}", self.pos))
        }
    }

    fn skip_digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn skip_number(&mut self) -> Result<(), String> {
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
                self.skip_digits();
            }
            _ => return Err(format!("invalid number at {}", self.pos)),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if self.skip_digits() == 0 {
                return Err(format!("expected digit after '.' at {}", self.pos));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.skip_digits() == 0 {
                return Err(format!("expected digit in exponent at {}", self.pos));
            }
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let mut out = String::new();
        self.read_string(Some(&mut out))?;
        Ok(out)
    }

    fn read_string(&mut self, mut out: Option<&mut String>) -> Result<(), String> {
        self.pos += 1;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(());
            }
            if b == b'\\' {
                let ch = self.parse_escape()?;
                if let Some(buf) = out.as_deref_mut() {
                    buf.push(ch);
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
                if let Some(buf) = out.as_deref_mut() {
                    let s = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|e| format!("invalid utf-8 in string: {e}"))?;
                    buf.push_str(s);
                }
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_escape(&mut self) -> Result<char, String> {
        self.pos += 1;
        let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
        self.pos += 1;
        match esc {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'/' => Ok('/'),
            b'b' => Ok('\u{0008}'),
            b'f' => Ok('\u{000c}'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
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
                    char::from_u32(cp).ok_or_else(|| "invalid codepoint".to_string())
                } else {
                    char::from_u32(code as u32).ok_or_else(|| "invalid codepoint".to_string())
                }
            }
            _ => Err(format!("invalid escape '\\{}'", esc as char)),
        }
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

    fn validate(input: &str) -> Result<(), String> {
        let mut p = Parser::new(input);
        p.skip_value()?;
        p.finish()
    }

    #[test]
    fn parse_number_accepts_valid_rfc8259_numbers() {
        for valid in ["0", "-0", "42", "-123", "0.5", "-0.25", "1e10", "1E-10", "3.14e+2"] {
            assert!(validate(valid).is_ok(), "expected valid number: {valid}");
        }
    }

    #[test]
    fn parse_number_rejects_malformed_numbers() {
        for invalid in [
            "-", "--1", "01", "-01", "1.", ".5", "1e", "1e+", "1e-", "1.2.3", "1--2", "1e2e3", "+1",
        ] {
            assert!(validate(invalid).is_err(), "expected invalid number: {invalid}");
        }
    }

    #[test]
    fn rejects_control_bytes_unpaired_surrogates_and_excess_depth() {
        assert!(validate("\"a\nb\"").is_err());
        assert!(validate(r#""\uD83D""#).is_err());
        assert!(validate(r#""\uDC00""#).is_err());
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert!(validate(&deep).is_err());
    }

    #[test]
    fn action_spec_parses_and_validates_required_fields() {
        let raw = r#"{"kind":"rustc","cwd":"/src","env":{"A":"1","IGNORED":2},"argv":["rustc","-v"],"extra":[1,2]}"#;
        let spec = ActionSpec::parse_str(raw).unwrap();
        assert_eq!(spec.kind, "rustc");
        assert_eq!(spec.cwd, "/src");
        assert_eq!(spec.env, BTreeMap::from([("A".to_string(), "1".to_string())]));
        assert_eq!(spec.argv, vec!["rustc", "-v"]);

        assert!(ActionSpec::parse_str(r#"{"cwd":"/src","argv":[]}"#).is_err());
        assert!(ActionSpec::parse_str(r#"{"argv":["rustc"]}"#).is_err());
        assert!(ActionSpec::parse_str(r#"{"cwd":"/src","argv":[1]}"#).is_err());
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
    fn parse_rustc_message_distinguishes_artifacts_null_rendered_and_plain_lines() {
        let artifact = r#"{"$message_type":"artifact","artifact":"/out/libfoo.rmeta","emit":"metadata"}"#;
        assert_eq!(
            parse_rustc_message(artifact),
            Some(RustcMessage::Artifact { emit: "metadata".to_string() })
        );

        let null_rendered = r#"{"$message_type":"diagnostic","level":"note","rendered":null}"#;
        assert_eq!(
            parse_rustc_message(null_rendered),
            Some(RustcMessage::Diagnostic { level: "note".to_string(), rendered: None })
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
