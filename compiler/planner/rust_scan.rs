//! Zero-dependency Rust source scanner for crate-root `mod` declarations,
//! `#[cfg(test)] mod <name>;` external test modules, and cross-package file/folder
//! inputs (`include*!`, `#[path]`, `#[folder]`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::exit;

use crate::json::JsonWriter;

/// Minimum total `.rs` source bytes in a workspace package before attaching a
/// `-C incremental` cache volume; below this, cold `rustc -O0` beats dep-graph
/// I/O, archive normalization, and volume sync overhead.
pub const MIN_INCREMENTAL_SOURCE_BYTES: u64 = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberScan {
    pub extras: Vec<String>,
    pub cfg_test_excludes: Vec<String>,
    pub rs_bytes: u64,
    pub incremental: bool,
}

impl MemberScan {
    pub fn to_json_string(&self) -> String {
        let mut w = JsonWriter::new();
        w.write_object(|obj| {
            obj.field_str_array("cfgTestExcludes", &self.cfg_test_excludes);
            obj.field_str_array("extras", &self.extras);
            obj.field_bool("incremental", self.incremental);
        });
        w.into_string()
    }
}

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

pub fn cmd_scan_member(args: &[OsString]) -> Result<(), String> {
    if args.len() < 2 {
        eprintln!("usage: planner scan-member <dir> <pkg-dir> [--root <root>]... [-- <member>...]");
        exit(2);
    }
    let dir = Path::new(&args[0]);
    let pkg_dir = clean_rel_dir(&args[1].to_string_lossy());
    let mut roots = Vec::new();
    let mut members = Vec::new();
    let mut i = 2;
    while i < args.len() {
        let arg = args[i].to_string_lossy();
        if arg == "--" {
            for raw in &args[i + 1..] {
                let m = clean_rel_dir(&raw.to_string_lossy());
                if !m.is_empty() {
                    members.push(m);
                }
            }
            break;
        } else if arg == "--root" {
            let Some(next) = args.get(i + 1) else {
                return Err("scan-member: --root requires an argument".to_string());
            };
            let clean = next.to_string_lossy().trim_start_matches("./").trim_start_matches('/').to_string();
            if !clean.is_empty() {
                roots.push(clean);
            }
            i += 2;
        } else {
            return Err(format!("scan-member: unexpected argument {arg}"));
        }
    }
    let scan = scan_member_in_dir(dir, &pkg_dir, &roots, &members)?;
    println!("{}", scan.to_json_string());
    Ok(())
}

fn clean_rel_dir(raw: &str) -> String {
    let trimmed = raw.trim_matches('/').trim_start_matches("./").trim_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.to_string()
    }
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

pub fn scan_member_in_dir(
    dir: &Path,
    pkg_dir: &str,
    roots: &[String],
    members: &[String],
) -> Result<MemberScan, String> {
    let root_set: BTreeSet<&str> = roots.iter().map(String::as_str).collect();
    let mut extras = BTreeSet::new();
    let mut cfg_test_targets: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut non_test_decls: Vec<(String, String)> = Vec::new();
    let mut rs_bytes: u64 = 0;

    walk_rust_files(dir, dir, &mut |rel, full, file_len| {
        rs_bytes = rs_bytes.saturating_add(file_len);
        let Ok(src) = fs::read_to_string(full) else { return };
        if !members.is_empty() {
            let ws_rel = if pkg_dir.is_empty() {
                rel.to_string()
            } else {
                format!("{pkg_dir}/{rel}")
            };
            extras.extend(scan_source_extras(&src, &ws_rel, members));
        }
        let is_root = root_set.contains(rel);
        let (test_mods, prod_mods) = scan_cfg_test_modules(&src, rel, is_root);
        for (file_pat, dir_pat) in test_mods {
            cfg_test_targets
                .entry(file_pat)
                .and_modify(|existing| {
                    if existing.is_none() {
                        *existing = dir_pat.clone();
                    }
                })
                .or_insert(dir_pat);
        }
        for target in prod_mods {
            non_test_decls.push((rel.to_string(), target));
        }
    })?;

    // Drop any candidate that is also declared without #[cfg(test)] or is a crate root itself.
    let mut cfg_test_excludes = BTreeSet::new();
    for (file_pat, dir_pat) in cfg_test_targets {
        let mod_rs = file_pat
            .strip_suffix(".rs")
            .map(|stem| format!("{stem}/mod.rs"));
        let used_in_prod = non_test_decls.iter().any(|(_, target)| {
            target == &file_pat || mod_rs.as_deref() == Some(target.as_str())
        }) || root_set.contains(file_pat.as_str());
        if used_in_prod {
            continue;
        }
        cfg_test_excludes.insert(file_pat.clone());
        if let Some(glob) = dir_pat {
            let prefix = glob.trim_end_matches("/**/*.rs");
            let is_under_prefix = |path: &str| {
                path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/')
            };
            let root_under = root_set.iter().any(|r| is_under_prefix(r));
            // Suppress the directory glob if a file outside the test module's own subtree
            // references a file beneath it without #[cfg(test)] (e.g. #[path = "tests/fixtures.rs"]).
            let prod_under = non_test_decls.iter().any(|(declarer, target)| {
                is_under_prefix(target) && declarer != &file_pat && !is_under_prefix(declarer)
            });
            if !root_under && !prod_under {
                cfg_test_excludes.insert(glob);
            }
        }
    }

    Ok(MemberScan {
        extras: extras.into_iter().collect(),
        cfg_test_excludes: cfg_test_excludes.into_iter().collect(),
        rs_bytes,
        incremental: rs_bytes >= MIN_INCREMENTAL_SOURCE_BYTES,
    })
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

fn walk_rust_files(
    root: &Path,
    current: &Path,
    visit: &mut impl FnMut(&str, &Path, u64),
) -> Result<(), String> {
    let entries = fs::read_dir(current).map_err(|e| format!("read_dir {}: {e}", current.display()))?;
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            walk_rust_files(root, &path, visit)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") && path.is_file() {
            let len = fs::metadata(&path).map_or(meta.len(), |m| m.len());
            if let Ok(rel) = path.strip_prefix(root) {
                visit(&rel.to_string_lossy().replace('\\', "/"), &path, len);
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

/// External `mod <name>;` targets gated by `#[cfg(test)]` (or `#[cfg(all(test, ...))]`,
/// stacked attrs, or nested inside `#[cfg(test)] mod inline { ... }`), alongside all
/// non-test external module paths declared in the same file so dual-declared modules
/// (e.g. `#[cfg(test)] pub mod x; #[cfg(not(test))] mod x;`) are never excluded.
pub fn scan_cfg_test_modules(
    src: &str,
    rel_path: &str,
    is_crate_root: bool,
) -> (Vec<(String, Option<String>)>, Vec<String>) {
    let clean = rel_path.trim_start_matches("./").trim_start_matches('/');
    let base_dir = module_child_dir(clean, is_crate_root);
    let tokens = tokenize(src);
    let mut cfg_test = BTreeMap::new();
    let mut non_test = BTreeSet::new();
    scan_mod_block(&tokens, &base_dir, false, &mut cfg_test, &mut non_test);
    (cfg_test.into_iter().collect(), non_test.into_iter().collect())
}

fn module_child_dir(clean_rel: &str, is_crate_root: bool) -> Vec<String> {
    let (parent, file) = match clean_rel.rsplit_once('/') {
        Some((p, f)) => (p, f),
        None => ("", clean_rel),
    };
    let mut segs: Vec<String> = if parent.is_empty() {
        Vec::new()
    } else {
        parent.split('/').map(str::to_string).collect()
    };
    let directory_scoped = is_crate_root
        || matches!(file, "lib.rs" | "main.rs" | "mod.rs" | "build.rs");
    if !directory_scoped {
        if let Some(stem) = file.strip_suffix(".rs") {
            if !stem.is_empty() {
                segs.push(stem.to_string());
            }
        }
    }
    segs
}

fn scan_mod_block(
    tokens: &[Token<'_>],
    dir_stack: &[String],
    inherited_cfg_test: bool,
    cfg_test: &mut BTreeMap<String, Option<String>>,
    non_test: &mut BTreeSet<String>,
) {
    let mut i = 0;
    let mut has_cfg_test = false;
    let mut path_attr: Option<&str> = None;

    while i < tokens.len() {
        if tokens[i] == Token::Punct(b'#') {
            if tokens.get(i + 1) == Some(&Token::Punct(b'!'))
                && tokens.get(i + 2) == Some(&Token::Punct(b'['))
            {
                i = skip_delimited(tokens, i + 2);
                continue;
            }
            if tokens.get(i + 1) == Some(&Token::Punct(b'[')) {
                let end = skip_delimited(tokens, i + 1);
                if end > i + 2 {
                    let inner = &tokens[i + 2..end - 1];
                    if attr_requires_cfg_test(inner) {
                        has_cfg_test = true;
                    }
                    if let Some(p) = attr_path_value(inner) {
                        path_attr = Some(p);
                    }
                }
                i = end;
                continue;
            }
        }

        let mut cur = i;
        if tokens.get(cur) == Some(&Token::Ident("pub")) {
            cur += 1;
            if tokens.get(cur) == Some(&Token::Punct(b'(')) {
                cur = skip_delimited(tokens, cur);
            }
        }

        if tokens.get(cur) == Some(&Token::Ident("mod")) {
            if let Some(Token::Ident(name) | Token::RawIdent(name)) = tokens.get(cur + 1) {
                let is_test = inherited_cfg_test || has_cfg_test;
                match tokens.get(cur + 2) {
                    Some(Token::Punct(b';')) => {
                        record_mod_decl(dir_stack, name, path_attr, is_test, cfg_test, non_test);
                        has_cfg_test = false;
                        path_attr = None;
                        i = cur + 3;
                        continue;
                    }
                    Some(Token::Punct(b'{')) => {
                        let end = skip_delimited(tokens, cur + 2);
                        let next_dir = if let Some(raw_path) = path_attr {
                            if raw_path.starts_with('/') || raw_path.starts_with('$') {
                                None
                            } else {
                                let base_refs: Vec<&str> = dir_stack.iter().map(String::as_str).collect();
                                normalize_relative(&base_refs, raw_path).map(|resolved| {
                                    if resolved.is_empty() {
                                        Vec::new()
                                    } else {
                                        resolved.split('/').map(str::to_string).collect()
                                    }
                                })
                            }
                        } else {
                            let mut child = dir_stack.to_vec();
                            child.push((*name).to_string());
                            Some(child)
                        };
                        if let Some(child_dir) = next_dir {
                            if end > cur + 3 {
                                scan_mod_block(
                                    &tokens[cur + 3..end - 1],
                                    &child_dir,
                                    is_test,
                                    cfg_test,
                                    non_test,
                                );
                            }
                        }
                        has_cfg_test = false;
                        path_attr = None;
                        i = end;
                        continue;
                    }
                    _ => {}
                }
            }
        }

        i = skip_item(tokens, i);
        has_cfg_test = false;
        path_attr = None;
    }
}

fn record_mod_decl(
    dir_stack: &[String],
    name: &str,
    path_attr: Option<&str>,
    is_test: bool,
    cfg_test: &mut BTreeMap<String, Option<String>>,
    non_test: &mut BTreeSet<String>,
) {
    let base_refs: Vec<&str> = dir_stack.iter().map(String::as_str).collect();
    if let Some(raw) = path_attr {
        if raw.starts_with('/') || raw.starts_with('$') {
            return;
        }
        let Some(resolved) = normalize_relative(&base_refs, raw) else {
            return;
        };
        if !resolved.ends_with(".rs") {
            return;
        }
        if is_test {
            let dir_glob = resolved
                .strip_suffix("/mod.rs")
                .map(|parent| format!("{parent}/**/*.rs"));
            cfg_test.entry(resolved).or_insert(dir_glob);
        } else {
            non_test.insert(resolved);
        }
        return;
    }

    let prefix = if dir_stack.is_empty() {
        String::new()
    } else {
        format!("{}/", dir_stack.join("/"))
    };
    let file_pat = format!("{prefix}{name}.rs");
    let dir_glob = format!("{prefix}{name}/**/*.rs");
    if is_test {
        cfg_test.insert(file_pat, Some(dir_glob));
    } else {
        non_test.insert(file_pat);
        non_test.insert(format!("{prefix}{name}/mod.rs"));
    }
}

fn attr_path_value<'a>(attr: &[Token<'a>]) -> Option<&'a str> {
    if attr.len() == 3
        && attr[0] == Token::Ident("path")
        && attr[1] == Token::Punct(b'=')
    {
        if let Token::Str(val) = attr[2] {
            return Some(val);
        }
    }
    None
}

fn attr_requires_cfg_test(attr: &[Token<'_>]) -> bool {
    if attr.first() != Some(&Token::Ident("cfg")) || attr.get(1) != Some(&Token::Punct(b'(')) {
        return false;
    }
    let end = skip_delimited(attr, 1);
    end == attr.len() && end > 2 && cfg_expr_requires_test(&attr[2..end - 1])
}

fn cfg_expr_requires_test(expr: &[Token<'_>]) -> bool {
    let expr = strip_trailing_comma(expr);
    if expr == [Token::Ident("test")] {
        return true;
    }
    if expr.len() >= 3 && expr[1] == Token::Punct(b'(') {
        let end = skip_delimited(expr, 1);
        if end == expr.len() {
            let args: Vec<&[Token<'_>]> = split_top_level_commas(&expr[2..end - 1])
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect();
            return match expr[0] {
                Token::Ident("all") => args.iter().any(|part| cfg_expr_requires_test(part)),
                Token::Ident("any") => {
                    !args.is_empty() && args.iter().all(|part| cfg_expr_requires_test(part))
                }
                _ => false,
            };
        }
    }
    false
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

        let scan = scan_member_in_dir(
            &root.join("d"),
            "d",
            &["src/lib.rs".to_string()],
            &members(&["d"]),
        )
        .expect("scan member");
        assert_eq!(
            scan.to_json_string(),
            r#"{"cfgTestExcludes":[],"extras":["schema/data.json"],"incremental":false}"#
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cfg_test_modules_handles_nested_compound_stacked_and_dual_decls() {
        let lib_src = r#"
            mod prod;
            #[cfg(test)]
            mod tests;
            #[allow(dead_code)]
            #[cfg(all(test, feature = "native"))]
            pub(crate) mod native_tests;
            #[cfg(any(all(test, unix), all(test, windows)))]
            mod os_tests;
            #[cfg(any(test, feature = "test-utils"))]
            mod shared_utils;
            #[cfg(not(test))]
            mod prod_only;
            #[cfg(feature = "test")]
            mod feature_named_test;
            #[cfg(test)]
            #[path = "custom_unit_tests.rs"]
            mod custom;
            #[cfg(test)]
            mod inline_helpers {
                mod fixtures;
            }
            mod inner {
                #[cfg(test)]
                mod inner_tests;
            }
            #[cfg(test)]
            pub mod dual;
            #[cfg(not(test))]
            mod dual;
            #[cfg(test)]
            fn helper() {
                mod inside_fn;
            }
            mod after_fn_attr;
        "#;
        let (test_mods, non_test) = scan_cfg_test_modules(lib_src, "src/lib.rs", true);
        let test_map: BTreeMap<String, Option<String>> = test_mods.into_iter().collect();
        assert_eq!(
            test_map.get("src/tests.rs"),
            Some(&Some("src/tests/**/*.rs".to_string()))
        );
        assert_eq!(
            test_map.get("src/native_tests.rs"),
            Some(&Some("src/native_tests/**/*.rs".to_string()))
        );
        assert_eq!(
            test_map.get("src/os_tests.rs"),
            Some(&Some("src/os_tests/**/*.rs".to_string()))
        );
        assert_eq!(test_map.get("src/custom_unit_tests.rs"), Some(&None));
        assert_eq!(
            test_map.get("src/inline_helpers/fixtures.rs"),
            Some(&Some("src/inline_helpers/fixtures/**/*.rs".to_string()))
        );
        assert_eq!(
            test_map.get("src/inner/inner_tests.rs"),
            Some(&Some("src/inner/inner_tests/**/*.rs".to_string()))
        );
        assert!(!test_map.contains_key("src/shared_utils.rs"));
        assert!(!test_map.contains_key("src/prod_only.rs"));
        assert!(!test_map.contains_key("src/feature_named_test.rs"));
        assert!(!test_map.contains_key("src/after_fn_attr.rs"));
        assert!(!test_map.contains_key("src/inside_fn.rs"));
        assert!(non_test.contains(&"src/dual.rs".to_string()));
        assert!(non_test.contains(&"src/prod.rs".to_string()));

        // Non-root submodule file (`src/app.rs`) resolves child `mod tests;` under `src/app/`.
        let (sub_test, _) = scan_cfg_test_modules("#[cfg(test)]\nmod tests;\n", "src/app.rs", false);
        assert_eq!(
            sub_test,
            vec![(
                "src/app/tests.rs".to_string(),
                Some("src/app/tests/**/*.rs".to_string()),
            )]
        );

        // Custom crate root (`src/a.rs` with `[lib] path = "src/a.rs"`) resolves under `src/`.
        let (custom_root, _) = scan_cfg_test_modules("#[cfg(test)]\nmod tests;\n", "src/a.rs", true);
        assert_eq!(
            custom_root,
            vec![(
                "src/tests.rs".to_string(),
                Some("src/tests/**/*.rs".to_string()),
            )]
        );
    }

    #[test]
    fn scan_member_combines_cfg_test_dual_exclusion_and_incremental_threshold() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "planner-member-scan-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src/app")).expect("mkdir");
        fs::write(
            root.join("src/lib.rs"),
            "mod app;\n#[cfg(test)]\npub mod dual;\n#[cfg(not(test))]\nmod dual;\n",
        )
        .expect("write lib");
        fs::write(root.join("src/app.rs"), "#[cfg(test)]\nmod tests;\n").expect("write app");
        fs::write(root.join("src/app/tests.rs"), "#[test] fn ok() {}\n").expect("write app tests");
        fs::write(root.join("src/dual.rs"), "pub fn x() {}\n").expect("write dual");

        let small = scan_member_in_dir(&root, ".", &["src/lib.rs".to_string()], &[]).expect("small");
        assert_eq!(
            small.cfg_test_excludes,
            vec!["src/app/tests.rs", "src/app/tests/**/*.rs"]
        );
        assert!(!small.incremental);
        assert!(small.rs_bytes < MIN_INCREMENTAL_SOURCE_BYTES);

        let padding = format!("// {}\n", "x".repeat(MIN_INCREMENTAL_SOURCE_BYTES as usize));
        fs::write(root.join("src/big.rs"), padding).expect("write big");
        let large = scan_member_in_dir(&root, ".", &["src/lib.rs".to_string()], &[]).expect("large");
        assert!(large.incremental);
        assert!(large.rs_bytes >= MIN_INCREMENTAL_SOURCE_BYTES);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cfg_test_glob_respects_external_prod_path_and_keeps_internal_test_submodules() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "planner-cfg-glob-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src/tests")).expect("mkdir tests");
        fs::create_dir_all(root.join("src/unit_only")).expect("mkdir unit_only");
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "#[cfg(test)]\nmod tests;\n",
                "#[path = \"tests/fixtures.rs\"]\nmod fixtures;\n",
                "#[cfg(test)]\nmod unit_only;\n",
                "#[cfg(test)]\n#[path = \"/abs/outside\"]\nmod abs_inline { mod skipped; }\n",
            ),
        )
        .expect("write lib");
        fs::write(root.join("src/tests/fixtures.rs"), "pub const X: u32 = 1;\n").expect("fixtures");
        fs::write(root.join("src/unit_only/mod.rs"), "mod helper;\n").expect("unit_only mod");
        fs::write(root.join("src/unit_only/helper.rs"), "pub fn h() {}\n").expect("helper");

        let scan = scan_member_in_dir(&root, ".", &["src/lib.rs".to_string()], &[]).expect("scan");
        // src/tests/**/*.rs is suppressed because src/lib.rs declares #[path = "tests/fixtures.rs"],
        // whereas src/unit_only/**/*.rs stays excluded even though src/unit_only/mod.rs declares mod helper;.
        assert_eq!(
            scan.cfg_test_excludes,
            vec!["src/tests.rs", "src/unit_only.rs", "src/unit_only/**/*.rs"]
        );

        let _ = fs::remove_dir_all(&root);
    }
}
