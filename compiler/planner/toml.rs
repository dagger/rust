//! Minimal pure-std TOML parser for Cargo.toml, Cargo.lock, and .cargo/config.toml.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum TomlValue {
    Str(String),
    Bool(bool),
    Int(i64),
    Float(f64),
    Array(Vec<TomlValue>),
    Table(BTreeMap<String, TomlValue>),
}

impl TomlValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            TomlValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            TomlValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[TomlValue]> {
        match self {
            TomlValue::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&BTreeMap<String, TomlValue>> {
        match self {
            TomlValue::Table(t) => Some(t),
            _ => None,
        }
    }

    pub fn as_table_mut(&mut self) -> Option<&mut BTreeMap<String, TomlValue>> {
        match self {
            TomlValue::Table(t) => Some(t),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&TomlValue> {
        self.as_table()?.get(key)
    }
}

pub fn parse(input: &str) -> Result<BTreeMap<String, TomlValue>, String> {
    let mut p = Parser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let mut root = TomlValue::Table(BTreeMap::new());
    let mut current_path: Vec<String> = Vec::new();
    let mut current_is_aot = false;

    loop {
        p.skip_ws_and_comments_and_newlines();
        if p.pos >= p.bytes.len() {
            break;
        }
        match p.peek() {
            Some(b'[') => {
                p.pos += 1;
                if p.peek() == Some(b'[') {
                    p.pos += 1;
                    let keys = p.parse_key_path()?;
                    p.skip_inline_ws();
                    if !p.bytes[p.pos..].starts_with(b"]]") {
                        return Err(format!("expected ']]' at byte {}", p.pos));
                    }
                    p.pos += 2;
                    p.skip_line_end()?;
                    ensure_aot_entry(&mut root, &keys)?;
                    current_path = keys;
                    current_is_aot = true;
                } else {
                    let keys = p.parse_key_path()?;
                    p.skip_inline_ws();
                    if p.peek() != Some(b']') {
                        return Err(format!("expected ']' at byte {}", p.pos));
                    }
                    p.pos += 1;
                    p.skip_line_end()?;
                    ensure_table(&mut root, &keys)?;
                    current_path = keys;
                    current_is_aot = false;
                }
            }
            _ => {
                let keys = p.parse_key_path()?;
                p.skip_inline_ws();
                if p.peek() != Some(b'=') {
                    return Err(format!("expected '=' at byte {}", p.pos));
                }
                p.pos += 1;
                p.skip_inline_ws();
                let val = p.parse_value()?;
                p.skip_line_end()?;
                let target = resolve_current_mut(&mut root, &current_path, current_is_aot)?;
                insert_key_path(target, &keys, val)?;
            }
        }
    }

    match root {
        TomlValue::Table(t) => Ok(t),
        _ => unreachable!(),
    }
}

fn ensure_table<'a>(root: &'a mut TomlValue, path: &[String]) -> Result<&'a mut BTreeMap<String, TomlValue>, String> {
    let mut cur = root;
    for seg in path {
        cur = match cur {
            TomlValue::Table(t) => t
                .entry(seg.clone())
                .or_insert_with(|| TomlValue::Table(BTreeMap::new())),
            TomlValue::Array(arr) => arr
                .last_mut()
                .ok_or_else(|| format!("empty array before {seg}"))?
                .as_table_mut()
                .ok_or_else(|| format!("array item not table before {seg}"))?
                .entry(seg.clone())
                .or_insert_with(|| TomlValue::Table(BTreeMap::new())),
            _ => return Err(format!("cannot index into non-table for {seg}")),
        };
    }
    cur.as_table_mut()
        .ok_or_else(|| format!("target {:?} is not a table", path))
}

fn ensure_aot_entry(root: &mut TomlValue, path: &[String]) -> Result<(), String> {
    if path.is_empty() {
        return Err("empty array-of-tables key".to_string());
    }
    let parent = ensure_table(root, &path[..path.len() - 1])?;
    let last = &path[path.len() - 1];
    let entry = parent
        .entry(last.clone())
        .or_insert_with(|| TomlValue::Array(Vec::new()));
    match entry {
        TomlValue::Array(arr) => {
            arr.push(TomlValue::Table(BTreeMap::new()));
            Ok(())
        }
        _ => Err(format!("key {last} is not an array of tables")),
    }
}

fn resolve_current_mut<'a>(
    root: &'a mut TomlValue,
    path: &[String],
    is_aot: bool,
) -> Result<&'a mut BTreeMap<String, TomlValue>, String> {
    if path.is_empty() {
        return root.as_table_mut().ok_or_else(|| "root not table".to_string());
    }
    let mut cur = root;
    for (i, seg) in path.iter().enumerate() {
        let is_last = i + 1 == path.len();
        cur = match cur {
            TomlValue::Table(t) => t
                .get_mut(seg)
                .ok_or_else(|| format!("missing table {seg}"))?,
            TomlValue::Array(arr) => arr
                .last_mut()
                .ok_or_else(|| format!("empty array for {seg}"))?
                .as_table_mut()
                .ok_or_else(|| format!("array item not table for {seg}"))?
                .get_mut(seg)
                .ok_or_else(|| format!("missing table {seg}"))?,
            _ => return Err(format!("non-table at {seg}")),
        };
        if is_last && is_aot {
            cur = match cur {
                TomlValue::Array(arr) => arr
                    .last_mut()
                    .ok_or_else(|| format!("empty aot {seg}"))?,
                _ => return Err(format!("expected aot at {seg}")),
            };
        }
    }
    cur.as_table_mut()
        .ok_or_else(|| format!("current path {:?} is not a table", path))
}

fn insert_key_path(
    table: &mut BTreeMap<String, TomlValue>,
    keys: &[String],
    val: TomlValue,
) -> Result<(), String> {
    if keys.is_empty() {
        return Err("empty key path".to_string());
    }
    let mut cur = table;
    for seg in &keys[..keys.len() - 1] {
        let next = cur
            .entry(seg.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        cur = next
            .as_table_mut()
            .ok_or_else(|| format!("dotted key conflict at {seg}"))?;
    }
    cur.insert(keys[keys.len() - 1].clone(), val);
    Ok(())
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_inline_ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t') {
            self.pos += 1;
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') {
            while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                self.pos += 1;
            }
        }
    }

    fn skip_ws_and_comments_and_newlines(&mut self) {
        loop {
            let start = self.pos;
            while self.pos < self.bytes.len()
                && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
            {
                self.pos += 1;
            }
            self.skip_comment();
            if self.pos == start {
                break;
            }
        }
    }

    fn skip_line_end(&mut self) -> Result<(), String> {
        self.skip_inline_ws();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(c) => Err(format!("unexpected trailing byte 0x{c:02x} at {}", self.pos)),
        }
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut keys = Vec::new();
        loop {
            self.skip_inline_ws();
            keys.push(self.parse_key_segment()?);
            self.skip_inline_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(keys)
    }

    fn parse_key_segment(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(b'"') => self.parse_basic_string(),
            Some(b'\'') => self.parse_literal_string(),
            Some(_) => {
                let start = self.pos;
                while self.pos < self.bytes.len() {
                    let b = self.bytes[self.pos];
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(format!("expected key at byte {}", self.pos));
                }
                Ok(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
            }
            None => Err("unexpected EOF while parsing key".to_string()),
        }
    }

    fn parse_value(&mut self) -> Result<TomlValue, String> {
        self.skip_inline_ws();
        if self.bytes[self.pos..].starts_with(b"\"\"\"") {
            return self.parse_multiline_basic_string().map(TomlValue::Str);
        }
        if self.bytes[self.pos..].starts_with(b"'''") {
            return self.parse_multiline_literal_string().map(TomlValue::Str);
        }
        match self.peek() {
            Some(b'"') => self.parse_basic_string().map(TomlValue::Str),
            Some(b'\'') => self.parse_literal_string().map(TomlValue::Str),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(_) => self.parse_scalar(),
            None => Err("unexpected EOF while parsing value".to_string()),
        }
    }

    fn parse_array(&mut self) -> Result<TomlValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments_and_newlines();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(TomlValue::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws_and_comments_and_newlines();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(TomlValue::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' in array at {}", self.pos)),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<TomlValue, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws_and_comments_and_newlines();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(TomlValue::Table(map));
            }
            let keys = self.parse_key_path()?;
            self.skip_inline_ws();
            if self.peek() != Some(b'=') {
                return Err(format!("expected '=' in inline table at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            insert_key_path(&mut map, &keys, val)?;
            self.skip_ws_and_comments_and_newlines();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(TomlValue::Table(map));
                }
                _ => return Err(format!("expected ',' or '}}' in inline table at {}", self.pos)),
            }
        }
    }

    fn parse_scalar(&mut self) -> Result<TomlValue, String> {
        let start = self.pos;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b'#' => break,
                _ => self.pos += 1,
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid utf-8 scalar")?;
        if raw == "true" {
            return Ok(TomlValue::Bool(true));
        }
        if raw == "false" {
            return Ok(TomlValue::Bool(false));
        }
        let cleaned = raw.replace('_', "");
        if let Some(hex) = cleaned.strip_prefix("0x") {
            if let Ok(n) = i64::from_str_radix(hex, 16) {
                return Ok(TomlValue::Int(n));
            }
        } else if let Some(oct) = cleaned.strip_prefix("0o") {
            if let Ok(n) = i64::from_str_radix(oct, 8) {
                return Ok(TomlValue::Int(n));
            }
        } else if let Some(bin) = cleaned.strip_prefix("0b") {
            if let Ok(n) = i64::from_str_radix(bin, 2) {
                return Ok(TomlValue::Int(n));
            }
        } else if let Ok(n) = cleaned.parse::<i64>() {
            return Ok(TomlValue::Int(n));
        } else if let Ok(f) = cleaned.parse::<f64>() {
            return Ok(TomlValue::Float(f));
        }
        // Dates/times or other literals: preserve as string.
        Ok(TomlValue::Str(raw.to_string()))
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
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
                self.parse_escape(&mut out, false)?;
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| format!("invalid utf-8 in TOML string: {e}"))?;
                out.push_str(s);
            }
        }
        Err("unterminated TOML basic string".to_string())
    }

    fn parse_multiline_basic_string(&mut self) -> Result<String, String> {
        self.pos += 3; // '"""'
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos..].starts_with(b"\"\"\"") {
                self.pos += 3;
                while self.peek() == Some(b'"') {
                    out.push('"');
                    self.pos += 1;
                }
                return Ok(out);
            }
            if self.bytes[self.pos] == b'\\' {
                self.pos += 1;
                self.parse_escape(&mut out, true)?;
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'\\'
                    && !self.bytes[self.pos..].starts_with(b"\"\"\"")
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| format!("invalid utf-8 in multiline TOML string: {e}"))?;
                out.push_str(s);
            }
        }
        Err("unterminated multiline TOML string".to_string())
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        self.pos += 1; // '\''
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\'' {
            self.pos += 1;
        }
        if self.pos >= self.bytes.len() {
            return Err("unterminated TOML literal string".to_string());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid utf-8 in literal string")?
            .to_string();
        self.pos += 1;
        Ok(s)
    }

    fn parse_multiline_literal_string(&mut self) -> Result<String, String> {
        self.pos += 3;
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let start = self.pos;
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos..].starts_with(b"'''") {
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| "invalid utf-8")?
                    .to_string();
                self.pos += 3;
                return Ok(s);
            }
            self.pos += 1;
        }
        Err("unterminated multiline literal string".to_string())
    }

    fn parse_escape(&mut self, out: &mut String, multiline: bool) -> Result<(), String> {
        let esc = *self.bytes.get(self.pos).ok_or("unterminated TOML escape")?;
        self.pos += 1;
        match esc {
            b'b' => out.push('\u{0008}'),
            b't' => out.push('\t'),
            b'n' => out.push('\n'),
            b'f' => out.push('\u{000c}'),
            b'r' => out.push('\r'),
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'u' => {
                let cp = self.parse_hex(4)?;
                out.push(char::from_u32(cp).ok_or("invalid \\u codepoint")?);
            }
            b'U' => {
                let cp = self.parse_hex(8)?;
                out.push(char::from_u32(cp).ok_or("invalid \\U codepoint")?);
            }
            b' ' | b'\t' | b'\r' | b'\n' if multiline => {
                while self.pos < self.bytes.len()
                    && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
                {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid TOML escape '\\{}'", esc as char)),
        }
        Ok(())
    }

    fn parse_hex(&mut self, n: usize) -> Result<u32, String> {
        if self.pos + n > self.bytes.len() {
            return Err("short hex escape".to_string());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + n])
            .map_err(|_| "invalid utf-8 hex")?;
        self.pos += n;
        u32::from_str_radix(s, 16).map_err(|_| format!("invalid hex {s}"))
    }
}
