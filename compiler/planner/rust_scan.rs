//! Zero-dependency Rust source scanner for crate-root `mod` declarations
//! and cross-package file/folder inputs (`include*!`, `#[path]`, `#[folder]`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::exit;

use crate::json::JsonWriter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Ident(&'a str),
    RawIdent(&'a str),
    Str(&'a str),
    Punct(u8),
    Other,
}

#[derive(Clone, Copy)]
enum PathBase {
    FileDir,
    PackageDir,
}

pub fn cmd_scan_roots(args: &[OsString]) -> Result<(), String> {
    if args.is_empty() {
        eprintln!("usage: planner scan-roots <dir> [root1 root2 ...]");
        exit(2);
    }
    let dir = Path::new(&args[0]);
    let roots: Vec<String> = args[1..]
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    println!("{}", write_string_list_map(&scan_roots_in_dir(dir, &roots)));
    Ok(())
}

pub fn cmd_scan_extras(args: &[OsString]) -> Result<(), String> {
    if args.is_empty() {
        eprintln!("usage: planner scan-extras <dir> [member1 member2 ...]");
        exit(2);
    }
    let dir = Path::new(&args[0]);
    let members: Vec<String> = args[1..]
        .iter()
        .map(|a| a.to_string_lossy().trim_matches('/').trim_start_matches("./").to_string())
        .filter(|m| !m.is_empty() && m != ".")
        .collect();
    println!("{}", write_string_list_map(&scan_extras_in_dir(dir, &members)?));
    Ok(())
}

fn scan_roots_in_dir(dir: &Path, roots: &[String]) -> BTreeMap<String, Vec<String>> {
    let mut by_root = BTreeMap::new();
    for raw in roots {
        let clean = raw.trim_start_matches("./").trim_start_matches('/');
        if clean.is_empty() {
            continue;
        }
        if let Ok(src) = fs::read_to_string(dir.join(clean)) {
            let modules = scan_root_modules(&src);
            if !modules.is_empty() {
                by_root.insert(clean.to_string(), modules);
            }
        }
    }
    by_root
}

fn scan_extras_in_dir(
    dir: &Path,
    members: &[String],
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut by_reader: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if !members.is_empty() {
        walk_rust_files(dir, dir, &mut |rel, full| {
            let Ok(src) = fs::read_to_string(full) else { return };
            let extras = scan_source_extras(&src, rel, members);
            if !extras.is_empty() {
                let reader = owner(rel, members);
                let key = if reader == "." { "" } else { reader };
                by_reader.entry(key.to_string()).or_default().extend(extras);
            }
        })?;
    }
    Ok(by_reader.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect())
}

fn write_string_list_map(map: &BTreeMap<String, Vec<String>>) -> String {
    let mut w = JsonWriter::new();
    w.write_object(|obj| {
        for (k, vals) in map {
            obj.field_str_array(k, vals);
        }
    });
    w.into_string()
}

fn walk_rust_files(root: &Path, current: &Path, visit: &mut impl FnMut(&str, &Path)) -> Result<(), String> {
    let entries = fs::read_dir(current).map_err(|e| format!("read_dir {}: {e}", current.display()))?;
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            walk_rust_files(root, &path, visit)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") && path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                visit(&rel.to_string_lossy().replace('\\', "/"), &path);
            }
        }
    }
    Ok(())
}

/// Top-level external `mod <name>;` declarations, skipping inline blocks and `#[path = ...]`.
pub fn scan_root_modules(src: &str) -> Vec<String> {
    let tokens = tokenize(src);
    let mut modules = BTreeSet::new();
    let (mut i, mut has_path_attr) = (0, false);

    while i < tokens.len() {
        if tokens[i] == Token::Punct(b'#') {
            if tokens.get(i + 1) == Some(&Token::Punct(b'!')) && tokens.get(i + 2) == Some(&Token::Punct(b'[')) {
                i = skip_delimited(&tokens, i + 2);
                continue;
            }
            if tokens.get(i + 1) == Some(&Token::Punct(b'[')) {
                let end = skip_delimited(&tokens, i + 1);
                if end > i + 2 && attr_has_key(&tokens[i + 2..end - 1], "path") {
                    has_path_attr = true;
                }
                i = end;
                continue;
            }
        }

        let mut cur = i;
        if tokens.get(cur) == Some(&Token::Ident("pub")) {
            cur += 1;
            if tokens.get(cur) == Some(&Token::Punct(b'(')) {
                cur = skip_delimited(&tokens, cur);
            }
        }

        if tokens.get(cur) == Some(&Token::Ident("mod")) {
            if let Some(Token::Ident(name) | Token::RawIdent(name)) = tokens.get(cur + 1) {
                match tokens.get(cur + 2) {
                    Some(Token::Punct(b';')) => {
                        if !has_path_attr {
                            modules.insert((*name).to_string());
                        }
                        has_path_attr = false;
                        i = cur + 3;
                        continue;
                    }
                    Some(Token::Punct(b'{')) => {
                        has_path_attr = false;
                        i = skip_delimited(&tokens, cur + 2);
                        continue;
                    }
                    _ => {}
                }
            }
        }

        i = skip_item(&tokens, i);
        has_path_attr = false;
    }

    modules.into_iter().collect()
}

/// Cross-package paths from `include!`, `include_str!`, `include_bytes!`, `#[path = "..."]`,
/// and `#[... folder = "..."]`, mapped to owning member or exact root subpath.
pub fn scan_source_extras(src: &str, rel_path: &str, members: &[String]) -> Vec<String> {
    let clean = rel_path.trim_start_matches("./").trim_start_matches('/');
    let reader = owner(clean, members);
    let file_dir: Vec<&str> = match clean.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir.split('/').collect(),
        _ => Vec::new(),
    };
    let pkg_dir: Vec<&str> = if reader == "." { Vec::new() } else { reader.split('/').collect() };

    let tokens = tokenize(src);
    let mut out = BTreeSet::new();
    let mut record = |base: PathBase, raw: &str, is_folder: bool| {
        let start = match base {
            PathBase::FileDir => file_dir.as_slice(),
            PathBase::PackageDir => pkg_dir.as_slice(),
        };
        let Some(target) = normalize_relative(start, raw) else { return };
        if !is_folder && (target.is_empty() || raw.ends_with('/')) {
            return;
        }
        if owner(&target, members) != reader {
            out.insert(extra_target(&target, members));
        }
    };

    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens[i], Token::Ident("include" | "include_str" | "include_bytes"))
            && tokens.get(i + 1) == Some(&Token::Punct(b'!'))
            && matches!(tokens.get(i + 2), Some(Token::Punct(b'(' | b'[' | b'{')))
        {
            let end = skip_delimited(&tokens, i + 2);
            if end > i + 3 {
                if let Some((base, path)) = parse_include_args(&tokens[i + 3..end - 1]) {
                    record(base, &path, false);
                }
            }
            i = end;
            continue;
        }

        if tokens[i] == Token::Punct(b'#') {
            let bracket = if tokens.get(i + 1) == Some(&Token::Punct(b'!')) { i + 2 } else { i + 1 };
            if tokens.get(bracket) == Some(&Token::Punct(b'[')) {
                let end = skip_delimited(&tokens, bracket);
                if end > bracket + 1 {
                    scan_attr_extras(&tokens[bracket + 1..end - 1], &mut record);
                }
                // Step inside `[...]` so `#[doc = include_str!(...)]` is also scanned.
                i = bracket + 1;
                continue;
            }
        }
        i += 1;
    }

    out.into_iter().collect()
}

fn scan_attr_extras(attr: &[Token<'_>], record: &mut impl FnMut(PathBase, &str, bool)) {
    for (idx, &tok) in attr.iter().enumerate() {
        let key_pos = idx == 0 || matches!(attr[idx - 1], Token::Punct(b',' | b'('));
        if !key_pos || attr.get(idx + 1) != Some(&Token::Punct(b'=')) {
            continue;
        }
        let Some(Token::Str(val)) = attr.get(idx + 2) else { continue };
        match tok {
            Token::Ident("path") => {
                if let Some((base, clean)) = classify_path(val, PathBase::FileDir) {
                    record(base, clean, false);
                }
            }
            Token::Ident("folder") => {
                if let Some((base, clean)) = classify_path(val, PathBase::PackageDir) {
                    record(base, clean, true);
                }
            }
            _ => {}
        }
    }
}

fn classify_path(raw: &str, default_base: PathBase) -> Option<(PathBase, &str)> {
    if let Some(rest) = raw.strip_prefix("$CARGO_MANIFEST_DIR") {
        Some((PathBase::PackageDir, rest))
    } else if raw.starts_with('/') {
        None
    } else {
        Some((default_base, raw))
    }
}

fn parse_include_args(inner: &[Token<'_>]) -> Option<(PathBase, String)> {
    let args = strip_trailing_comma(inner);
    if let [Token::Str(s)] = args {
        let (base, clean) = classify_path(s, PathBase::FileDir)?;
        return Some((base, clean.to_string()));
    }
    let concat_idx = match_macro_call(args, "concat")?;
    let end = skip_delimited(args, concat_idx + 2);
    if end != args.len() || end <= concat_idx + 3 {
        return None;
    }
    let mut from_manifest = false;
    let mut buf = String::new();
    for piece in split_top_level_commas(&args[concat_idx + 3..end - 1]) {
        match piece {
            [] => {}
            [Token::Str(s)] => {
                if buf.is_empty() && !from_manifest {
                    if let Some(rest) = s.strip_prefix("$CARGO_MANIFEST_DIR") {
                        from_manifest = true;
                        buf.push_str(rest);
                        continue;
                    }
                }
                buf.push_str(s);
            }
            _ if is_manifest_dir_env(piece) && buf.is_empty() && !from_manifest => {
                from_manifest = true;
            }
            _ => return None,
        }
    }
    if buf.is_empty() {
        return None;
    }
    if from_manifest {
        Some((PathBase::PackageDir, buf))
    } else if buf.starts_with('/') {
        None
    } else {
        Some((PathBase::FileDir, buf))
    }
}

fn is_manifest_dir_env(tokens: &[Token<'_>]) -> bool {
    let Some(idx) = match_macro_call(tokens, "env") else { return false };
    let end = skip_delimited(tokens, idx + 2);
    end == tokens.len()
        && end > idx + 3
        && strip_trailing_comma(&tokens[idx + 3..end - 1]) == [Token::Str("CARGO_MANIFEST_DIR")]
}

fn match_macro_call(tokens: &[Token<'_>], name: &str) -> Option<usize> {
    let mut i = 0;
    if tokens.get(i..i + 2) == Some(&[Token::Punct(b':'), Token::Punct(b':')]) {
        i += 2;
    }
    if matches!(tokens.get(i), Some(Token::Ident("std" | "core")))
        && tokens.get(i + 1..i + 3) == Some(&[Token::Punct(b':'), Token::Punct(b':')])
    {
        i += 3;
    }
    if tokens.get(i) == Some(&Token::Ident(name))
        && tokens.get(i + 1) == Some(&Token::Punct(b'!'))
        && matches!(tokens.get(i + 2), Some(Token::Punct(b'(' | b'[' | b'{')))
    {
        Some(i)
    } else {
        None
    }
}

fn strip_trailing_comma<'a>(tokens: &'a [Token<'a>]) -> &'a [Token<'a>] {
    tokens.strip_suffix(&[Token::Punct(b',')]).unwrap_or(tokens)
}

fn split_top_level_commas<'a>(tokens: &'a [Token<'a>]) -> Vec<&'a [Token<'a>]> {
    let (mut parts, mut start, mut depth) = (Vec::new(), 0, 0usize);
    for (idx, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Punct(b'(' | b'[' | b'{') => depth += 1,
            Token::Punct(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
            Token::Punct(b',') if depth == 0 => {
                parts.push(&tokens[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

fn attr_has_key(attr: &[Token<'_>], key: &str) -> bool {
    attr.iter().enumerate().any(|(idx, &tok)| {
        (idx == 0 || matches!(attr[idx - 1], Token::Punct(b',' | b'(')))
            && tok == Token::Ident(key)
            && attr.get(idx + 1) == Some(&Token::Punct(b'='))
    })
}

fn skip_item(tokens: &[Token<'_>], mut i: usize) -> usize {
    while i < tokens.len() {
        match tokens[i] {
            Token::Punct(b';') => return i + 1,
            Token::Punct(b'{') => return skip_delimited(tokens, i),
            Token::Punct(b'(' | b'[') => i = skip_delimited(tokens, i),
            _ => i += 1,
        }
    }
    i
}

fn skip_delimited(tokens: &[Token<'_>], start: usize) -> usize {
    let Some(&Token::Punct(open)) = tokens.get(start) else { return start.saturating_add(1) };
    let close = match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        _ => return start + 1,
    };
    let (mut depth, mut i) = (1usize, start + 1);
    while i < tokens.len() && depth > 0 {
        if let Token::Punct(p) = tokens[i] {
            if p == open {
                depth += 1;
            } else if p == close {
                depth -= 1;
            }
        }
        i += 1;
    }
    i
}

fn owner<'a>(path: &str, members: &'a [String]) -> &'a str {
    let mut best = ".";
    for m in members {
        let matched = path == m
            || (path.len() > m.len() && path.starts_with(m.as_str()) && path.as_bytes()[m.len()] == b'/');
        if matched && (best == "." || m.len() > best.len()) {
            best = m.as_str();
        }
    }
    best
}

fn extra_target(path: &str, members: &[String]) -> String {
    let own = owner(path, members);
    if own != "." {
        own.to_string()
    } else if path.is_empty() {
        ".".to_string()
    } else {
        path.to_string()
    }
}

fn normalize_relative(base: &[&str], rel: &str) -> Option<String> {
    if rel.is_empty()
        || rel
            .bytes()
            .any(|b| matches!(b, b'\\' | b'\n' | b'\r' | b'\t' | 0 | b'*' | b'?' | b'{' | b'}' | b'[' | b']'))
    {
        return None;
    }
    let mut parts = base.to_vec();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop()?;
        } else {
            parts.push(seg);
        }
    }
    Some(parts.join("/"))
}

fn tokenize(src: &str) -> Vec<Token<'_>> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(b"//") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if matches!(b, b'b' | b'c') && bytes.get(i + 1) == Some(&b'r') {
            if let Some((_, next)) = scan_raw_string(src, i + 2) {
                tokens.push(Token::Other);
                i = next;
            } else if let Some((id, next)) = scan_ident(src, i) {
                tokens.push(Token::Ident(id));
                i = next;
            } else {
                i += 1;
            }
        } else if b == b'r' {
            if let Some((s, next)) = scan_raw_string(src, i + 1) {
                tokens.push(Token::Str(s));
                i = next;
            } else if bytes.get(i + 1) == Some(&b'#') {
                if let Some((id, next)) = scan_ident(src, i + 2) {
                    tokens.push(Token::RawIdent(id));
                    i = next;
                } else {
                    tokens.push(Token::Ident("r"));
                    i += 1;
                }
            } else if let Some((id, next)) = scan_ident(src, i) {
                tokens.push(Token::Ident(id));
                i = next;
            } else {
                i += 1;
            }
        } else if matches!(b, b'b' | b'c') && bytes.get(i + 1) == Some(&b'"') {
            tokens.push(Token::Other);
            i = scan_quoted_string(src, i + 1).1;
        } else if b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
            if let Some(next) = skip_char_literal(src, i + 1) {
                tokens.push(Token::Other);
                i = next;
            } else {
                tokens.push(Token::Ident("b"));
                i += 1;
            }
        } else if b == b'"' {
            let (s, next) = scan_quoted_string(src, i);
            tokens.push(Token::Str(s));
            i = next;
        } else if b == b'\'' {
            // Distinguish char literals (`'a'`, `'"'`) from lifetimes (`'static`).
            if let Some(next) = skip_char_literal(src, i) {
                tokens.push(Token::Other);
                i = next;
            } else {
                tokens.push(Token::Punct(b'\''));
                i += 1;
            }
        } else if let Some((id, next)) = scan_ident(src, i) {
            tokens.push(Token::Ident(id));
            i = next;
        } else if b.is_ascii_digit() {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Other);
        } else if b < 0x80 {
            tokens.push(Token::Punct(b));
            i += 1;
        } else if let Some(ch) = src[i..].chars().next() {
            tokens.push(Token::Other);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    tokens
}

fn scan_ident(src: &str, start: usize) -> Option<(&str, usize)> {
    let first = src.get(start..)?.chars().next()?;
    if !(first == '_' || first.is_alphabetic()) {
        return None;
    }
    let mut end = start + first.len_utf8();
    for ch in src[end..].chars() {
        if ch == '_' || ch.is_alphanumeric() {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    Some((&src[start..end], end))
}

fn scan_raw_string(src: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    let mut pos = start;
    let mut hashes = 0usize;
    while bytes.get(pos) == Some(&b'#') {
        hashes += 1;
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    let content_start = pos;
    while pos < bytes.len() {
        if bytes[pos] == b'"'
            && pos + 1 + hashes <= bytes.len()
            && bytes[pos + 1..pos + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some((src.get(content_start..pos).unwrap_or(""), pos + 1 + hashes));
        }
        pos += 1;
    }
    Some(("", bytes.len()))
}

fn scan_quoted_string(src: &str, start: usize) -> (&str, usize) {
    let bytes = src.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() && bytes[i] != b'"' {
        if bytes[i] == b'\\' {
            i += 1;
            if let Some(ch) = src.get(i..).and_then(|s| s.chars().next()) {
                i += ch.len_utf8();
            }
        } else {
            i += 1;
        }
    }
    let content = src.get(start + 1..i).unwrap_or("");
    let next = if i < bytes.len() { i + 1 } else { i };
    (content, next)
}

fn skip_char_literal(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut i = start + 1;
    if *bytes.get(i)? == b'\\' {
        i += 1;
        match *bytes.get(i)? {
            b'x' => i += 3,
            b'u' if bytes.get(i + 1) == Some(&b'{') => {
                i += 2 + bytes[i + 2..].iter().position(|&b| b == b'}')? + 1;
            }
            _ => i += 1,
        }
    } else {
        let ch = src.get(i..)?.chars().next()?;
        if matches!(ch, '\'' | '\n' | '\r') {
            return None;
        }
        i += ch.len_utf8();
    }
    (bytes.get(i) == Some(&b'\'')).then_some(i + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn members(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn root_modules_multi_visibility_attrs_and_skips() {
        let src = r##"
#![allow(dead_code)]

// mod commented_out;
/*
   mod in_block_comment;
   /* nested comment with mod also_ignored; */
   mod still_in_block_comment;
*/

mod alpha;
pub mod beta;
pub(crate) mod gamma;
pub(in crate::alpha) mod delta;

#[cfg(unix)]
#[allow(unused)]
pub(super) mod epsilon;

#[path = "custom/alt.rs"]
mod with_path_attr;

#[cfg_attr(unix, path = "custom/unix.rs")]
pub mod with_cfg_path_attr;

#[cfg(test)]
mod inline_tests {
    mod nested_inside_inline;
}

fn helper<'a>(_s: &'a str) -> char {
    let _quote = '"';
    let _raw = r#"mod inside_raw_string;"#;
    let _s = "mod inside_string;";
    let _b = b"mod inside_byte_string;";
    mod inside_fn;
    '"'
}

macro_rules! decl {
    () => { mod inside_macro; };
}

mod r#type;
"##;
        assert_eq!(
            scan_root_modules(src),
            vec!["alpha", "beta", "delta", "epsilon", "gamma", "type"]
        );
    }

    #[test]
    fn source_extras_directives_and_false_positives() {
        let m = members(&["a", "b", "crates/sub", "d", "e"]);

        let src_sub = r#"
            const A: &str = include_str!("../x");
            const B: &[u8] = include_bytes!("../../../src/assets/marker");
            const C: &str = include_str!("../../b/data.txt");
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../gen.rs"));
            #[folder = "../../assets"]
            struct Assets;
            #[rust_embed(folder = "$CARGO_MANIFEST_DIR/../../embedded")]
            struct Embedded;
            // include_str!("../../../commented.txt")
            /* /* include_str!("../../../nested_comment.txt") */ */
            fn noise() {
                let _fixture = "../../../../rel/.git\n";
                let _fmt = format!("include_str!(\"../../../fake.txt\")");
                let _out = include!(concat!(env!("OUT_DIR"), "/generated.rs"));
                let _same = include_str!("../internal.txt");
            }
        "#;
        assert_eq!(
            scan_source_extras(src_sub, "crates/sub/src/lib.rs", &m),
            vec![
                "assets",
                "crates/b/data.txt",
                "crates/gen.rs",
                "embedded",
                "src/assets/marker",
            ]
        );

        let src_build = r#"
            #[path = "../shared.rs"]
            mod shared;
            const X: &str = include_str!("../x");
            const B: &str = include_str!("../b/file.txt");
        "#;
        assert_eq!(
            scan_source_extras(src_build, "a/build.rs", &m),
            vec!["b", "shared.rs", "x"]
        );

        let src_noise = r#"
            #[test]
            fn fixture() {
                let s = "../../../../rel/.git\n";
                let msg = format!("include_str!(\"../../secret.txt\")");
                assert!(!s.is_empty() && !msg.is_empty());
            }
        "#;
        assert!(scan_source_extras(src_noise, "e/src/lib.rs", &m).is_empty());
    }

    #[test]
    fn source_extras_root_vs_member_and_multiline_and_doc() {
        let m = members(&["lib", "macro", "app"]);
        let src_root = r#"
            #![doc = include_str!("../app/README.md")]
            pub const ONE: &str = include_str!("../lib/data/one.txt");
            pub const TWO: &str = include_str!(
                "../macro/data/long.txt"
            );
            pub const THREE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/app/data/three.txt"));
        "#;
        assert_eq!(
            scan_source_extras(src_root, "src/lib.rs", &m),
            vec!["app", "lib", "macro"]
        );

        let src_root_folder = r#"
            #[folder = ".."]
            struct WholeRoot;
        "#;
        assert_eq!(
            scan_source_extras(src_root_folder, "app/src/main.rs", &m),
            vec!["."]
        );
    }

    #[test]
    fn source_extras_ignores_escaping_above_workspace_root() {
        let m = members(&["a"]);
        let src = r#"const ESC: &str = include_str!("../../../outside.txt");"#;
        assert!(scan_source_extras(src, "a/src/lib.rs", &m).is_empty());
    }

    #[test]
    fn directory_scans_emit_canonical_json() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "planner-rust-scan-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::create_dir_all(root.join("d/src")).expect("mkdir d/src");
        fs::write(root.join("src/lib.rs"), "mod core;\nmod shared;\n").expect("write lib");
        fs::write(root.join("src/main.rs"), "mod cli;\npub(crate) mod shared;\n")
            .expect("write main");
        fs::write(
            root.join("d/src/lib.rs"),
            "pub const S: &str = include_str!(\"../../schema/data.json\");\n",
        )
        .expect("write d");

        let roots_json = write_string_list_map(&scan_roots_in_dir(
            &root,
            &["src/lib.rs".to_string(), "src/main.rs".to_string()],
        ));
        assert_eq!(
            roots_json,
            r#"{"src/lib.rs":["core","shared"],"src/main.rs":["cli","shared"]}"#
        );

        let extras_map = scan_extras_in_dir(&root, &members(&["d"])).expect("scan extras");
        let extras_json = write_string_list_map(&extras_map);
        assert_eq!(extras_json, r#"{"d":["schema/data.json"]}"#);

        let _ = fs::remove_dir_all(&root);
    }
}
