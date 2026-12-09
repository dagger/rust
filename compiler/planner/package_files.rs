//! The files a package consists of, as its manifest lists them (package.include).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::toml::{self, TomlValue};

const ALWAYS: &[&str] = &["Cargo.toml", "Cargo.lock"];
const READMES: &[&str] = &["README.md", "README.txt", "README"];

pub fn listed(manifest: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(manifest) else {
        return Vec::new();
    };
    let Ok(parsed) = toml::parse(&text) else {
        return Vec::new();
    };
    let Some(package) = parsed.get("package").and_then(TomlValue::as_table) else {
        return Vec::new();
    };
    let Some(directory) = manifest.parent() else {
        return Vec::new();
    };

    let needs_inherited = ["include", "readme", "license-file"]
        .iter()
        .any(|k| package.get(*k).and_then(TomlValue::as_table).is_some());
    let inherited = if needs_inherited {
        match workspace_package(directory) {
            Some(ws) => Some(ws),
            None => return Vec::new(),
        }
    } else {
        None
    };

    let setting = |key: &str| -> (Option<TomlValue>, PathBuf) {
        match package.get(key) {
            Some(TomlValue::Table(tbl)) => {
                if tbl.get("workspace").and_then(TomlValue::as_bool) == Some(true) {
                    if let Some((ref ws_dir, ref ws_pkg)) = inherited {
                        return (ws_pkg.get(key).cloned(), ws_dir.clone());
                    }
                }
                (None, directory.to_path_buf())
            }
            other => (other.cloned(), directory.to_path_buf()),
        }
    };

    let (rules_val, _) = setting("include");
    let Some(rules_arr) = rules_val.as_ref().and_then(TomlValue::as_array) else {
        return Vec::new();
    };
    if rules_arr.is_empty() || !rules_arr.iter().all(|v| v.as_str().is_some()) {
        return Vec::new();
    }

    let mut patterns: Vec<String> = ALWAYS.iter().map(|s| s.to_string()).collect();
    for item in rules_arr {
        let raw = item.as_str().unwrap();
        let rule = raw.trim_end_matches(' ').trim_end_matches('/');
        if rule.starts_with('!') || rule.contains('\\') {
            return Vec::new();
        }
        if !rule.is_empty() && !rule.starts_with('#') {
            if rule.contains('/') {
                patterns.push(rule.trim_start_matches('/').to_string());
            } else {
                patterns.push(format!("**/{rule}"));
            }
        }
    }

    let (readme_val, readme_base) = setting("readme");
    let mut extras: Vec<(String, PathBuf)> = match readme_val {
        None | Some(TomlValue::Bool(true)) => READMES
            .iter()
            .map(|r| (r.to_string(), readme_base.clone()))
            .collect(),
        Some(TomlValue::Str(s)) => vec![(s, readme_base)],
        _ => Vec::new(),
    };
    let (lic_val, lic_base) = setting("license-file");
    if let Some(TomlValue::Str(s)) = lic_val {
        extras.push((s, lic_base));
    }
    for (name, base) in extras {
        let joined = norm_path(&base.join(&name));
        if let Ok(rel) = joined.strip_prefix(directory) {
            patterns.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }

    dedup_preserve_order(patterns)
}

fn workspace_package(directory: &Path) -> Option<(PathBuf, BTreeMap<String, TomlValue>)> {
    let mut cur = Some(directory);
    while let Some(above) = cur {
        if let Ok(text) = fs::read_to_string(above.join("Cargo.toml")) {
            if let Ok(parsed) = toml::parse(&text) {
                if let Some(ws) = parsed.get("workspace").and_then(TomlValue::as_table) {
                    let pkg = ws
                        .get("package")
                        .and_then(TomlValue::as_table)
                        .cloned()
                        .unwrap_or_default();
                    return Some((above.to_path_buf(), pkg));
                }
            }
        }
        cur = above.parent();
    }
    None
}

/// Whether a directory filter of these patterns keeps the file at `path`.
pub fn keeps(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| glob_matches_or_prefix(p, path))
}

fn glob_matches_or_prefix(pattern: &str, path: &str) -> bool {
    if glob_match(pattern.as_bytes(), path.as_bytes()) {
        return true;
    }
    // Check if pattern matches any parent directory prefix of path (i.e. `pattern(/.*)?`).
    for (idx, b) in path.bytes().enumerate() {
        if b == b'/' && glob_match(pattern.as_bytes(), &path.as_bytes()[..idx]) {
            return true;
        }
    }
    false
}

/// Pure glob matcher matching `package_files.py`'s `expression(pattern)`:
/// `**/` -> `(.*/)?`, `**` -> `.*`, `*` -> `[^/]*`, `?` -> `[^/]`, all other chars literal.
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (m, n) = (pat.len(), text.len());
    // Recursive memoized DP (patterns and paths are short, < 256 bytes).
    let mut memo = vec![0u8; (m + 1) * (n + 1)];
    fn go(pat: &[u8], text: &[u8], i: usize, j: usize, memo: &mut [u8]) -> bool {
        let cols = text.len() + 1;
        let idx = i * cols + j;
        if memo[idx] != 0 {
            return memo[idx] == 2;
        }
        let ans = if i == pat.len() {
            j == text.len()
        } else if pat[i..].starts_with(b"**/") {
            // Matches zero directories, or any prefix ending in '/'.
            if go(pat, text, i + 3, j, memo) {
                true
            } else {
                let mut matched = false;
                for k in j..text.len() {
                    if text[k] == b'/' && go(pat, text, i + 3, k + 1, memo) {
                        matched = true;
                        break;
                    }
                }
                matched
            }
        } else if pat[i..].starts_with(b"**") {
            go(pat, text, i + 2, j, memo) || (j < text.len() && go(pat, text, i, j + 1, memo))
        } else if pat[i] == b'*' {
            go(pat, text, i + 1, j, memo)
                || (j < text.len() && text[j] != b'/' && go(pat, text, i, j + 1, memo))
        } else if pat[i] == b'?' {
            j < text.len() && text[j] != b'/' && go(pat, text, i + 1, j + 1, memo)
        } else {
            j < text.len() && pat[i] == text[j] && go(pat, text, i + 1, j + 1, memo)
        };
        memo[idx] = if ans { 2 } else { 1 };
        ans
    }
    go(pat, text, 0, 0, &mut memo)
}

pub fn norm_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}
