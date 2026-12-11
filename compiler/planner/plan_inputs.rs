//! Classify traced build-script filesystem accesses and `cargo:rerun-if-changed`
//! directives into minimal Dagger mount globs for a single workspace `build.rs`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::package_files::norm_path;

pub struct Paths<'a> {
    pub source: &'a Path,
}

impl Paths<'_> {
    fn norm_under_source(&self, path: &Path) -> Option<String> {
        let norm = norm_path(path);
        let rel = norm.strip_prefix(self.source).ok()?;
        let s = to_posix(rel);
        Some(if s == "." { String::new() } else { s })
    }

    /// Patterns under `source` that a single build-script execution lacked, or
    /// `None` when the script must fall back to the full workspace tree.
    pub fn script_needed(
        &self,
        pkg_dir: &Path,
        stdout: &[u8],
        trace_file: &Path,
        named_file: &Path,
        failed: bool,
    ) -> Option<Vec<String>> {
        let mut collector = ScriptCollector {
            paths: self,
            coverage: CoverageSet::from_file(named_file),
            dir_patterns: Vec::new(),
            file_patterns: Vec::new(),
            seen_out: BTreeSet::new(),
        };

        if trace_file.is_file() && !collector.ingest_trace_file(trace_file) {
            return None;
        }
        if !collector.ingest_directives(pkg_dir, stdout, failed) {
            return None;
        }
        Some(collector.into_patterns())
    }
}

struct CoverageSet {
    already: BTreeSet<String>,
    inc_files: BTreeSet<String>,
    inc_dirs: BTreeSet<String>,
    exc_dirs: BTreeSet<String>,
}

impl CoverageSet {
    fn from_file(named_file: &Path) -> Self {
        let mut set = Self {
            already: BTreeSet::new(),
            inc_files: BTreeSet::new(),
            inc_dirs: BTreeSet::new(),
            exc_dirs: BTreeSet::new(),
        };
        let text = fs::read_to_string(named_file).unwrap_or_default();
        for pat in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            set.already.insert(pat.to_string());
            if let Some(body) = pat.strip_prefix('!') {
                if let Some(d) = body.strip_suffix("/**") {
                    set.inc_dirs.insert(d.to_string());
                } else if body == "**" {
                    set.inc_dirs.insert(String::new());
                } else {
                    set.inc_files.insert(body.to_string());
                }
            } else if let Some(d) = pat.strip_suffix("/**") {
                set.exc_dirs.insert(d.to_string());
            }
        }
        set
    }

    fn is_excluded(&self, rel: &str) -> bool {
        self.exc_dirs.iter().any(|d| path_in_dir(rel, d))
    }

    fn is_covered(&self, rel: &str, is_dir: bool) -> bool {
        if self.is_excluded(rel) {
            return false;
        }
        let in_inc_dir =
            self.inc_dirs.contains("") || self.inc_dirs.iter().any(|d| path_in_dir(rel, d));
        if is_dir {
            in_inc_dir
        } else {
            self.inc_files.contains(rel) || in_inc_dir
        }
    }
}

struct ScriptCollector<'a> {
    paths: &'a Paths<'a>,
    coverage: CoverageSet,
    dir_patterns: Vec<String>,
    file_patterns: Vec<String>,
    seen_out: BTreeSet<String>,
}

impl ScriptCollector<'_> {
    fn emit(&mut self, pat: String, is_dir_pat: bool) {
        if self.coverage.already.contains(&pat) || !self.seen_out.insert(pat.clone()) {
            return;
        }
        if is_dir_pat {
            self.dir_patterns.push(pat);
        } else {
            self.file_patterns.push(pat);
        }
    }

    fn require_dir(&mut self, rel: &str) -> bool {
        if rel.is_empty() {
            return false;
        }
        if !self.coverage.is_covered(rel, true) {
            self.emit(format!("!{rel}/**"), true);
        }
        true
    }

    fn require_path(&mut self, rel: &str, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        if rel.is_empty() {
            return true;
        }
        let src_p = self.paths.source.join(rel);
        if is_symlink(&src_p) {
            let Ok(raw_target) = fs::read_link(&src_p) else {
                return false;
            };
            let target_abs = if raw_target.is_absolute() {
                raw_target
            } else {
                src_p
                    .parent()
                    .unwrap_or_else(|| Path::new("/"))
                    .join(raw_target)
            };
            let Some(target_rel) = self.paths.norm_under_source(&target_abs) else {
                return false;
            };
            if !self.coverage.is_covered(rel, false) {
                self.emit(format!("!{rel}"), false);
            }
            return self.require_path(&target_rel, depth + 1);
        }
        if src_p.is_file() {
            if !self.coverage.is_covered(rel, false) {
                self.emit(format!("!{rel}"), false);
            }
            return true;
        }
        if src_p.is_dir() {
            return true;
        }
        // Negative probe (ENOENT) or unmounted path: include both file and directory
        // globs so creating or mounting either invalidates this build script's key.
        if !self.coverage.is_covered(rel, false) {
            self.emit(format!("!{rel}"), false);
        }
        if !self.coverage.is_covered(rel, true) {
            self.emit(format!("!{rel}/**"), true);
        }
        true
    }

    fn ingest_trace_file(&mut self, trace_file: &Path) -> bool {
        let bytes = fs::read(trace_file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            if line == "UNSUPPORTED" {
                return false;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "DIR" if parts.len() == 2 => {
                    let Some(rel) = self.paths.norm_under_source(Path::new(parts[1])) else {
                        return false;
                    };
                    if !self.require_dir(&rel) {
                        return false;
                    }
                }
                "PATH" if parts.len() == 2 => {
                    if let Some(rel) = self.paths.norm_under_source(Path::new(parts[1])) {
                        if !self.require_path(&rel, 0) {
                            return false;
                        }
                    }
                }
                _ => {}
            }
        }
        true
    }

    fn ingest_directives(&mut self, pkg_dir: &Path, stdout: &[u8], failed: bool) -> bool {
        let mut declared = false;
        for (key, value) in parse_directives(stdout) {
            if key == "rerun-if-changed" {
                declared = true;
                if value.is_empty() {
                    return false;
                }
                if let Some(rel) = self.paths.norm_under_source(&pkg_dir.join(&value)) {
                    if rel.is_empty() {
                        return false;
                    }
                    let src_p = self.paths.source.join(&rel);
                    if src_p.is_dir() || value.ends_with('/') {
                        if !self.require_dir(&rel) {
                            return false;
                        }
                    } else if !self.require_path(&rel, 0) {
                        return false;
                    }
                }
            } else if key == "rerun-if-env-changed" {
                declared = true;
            }
        }
        if !failed && !declared && pkg_dir.starts_with(self.paths.source) {
            let Some(pkg_rel) = self.paths.norm_under_source(pkg_dir) else {
                return false;
            };
            if !self.require_dir(&pkg_rel) {
                return false;
            }
        }
        true
    }

    fn into_patterns(mut self) -> Vec<String> {
        self.dir_patterns.extend(self.file_patterns);
        self.dir_patterns
    }
}

fn parse_directives(bytes: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for line in text.lines() {
        let directive = if let Some(d) = line.strip_prefix("cargo::") {
            d
        } else if let Some(d) = line.strip_prefix("cargo:") {
            d
        } else {
            continue;
        };
        let (key, val) = match directive.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (directive.to_string(), String::new()),
        };
        out.push((key, val));
    }
    out
}

fn path_in_dir(rel: &str, dir: &str) -> bool {
    rel == dir || (rel.starts_with(dir) && rel.as_bytes().get(dir.len()) == Some(&b'/'))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}
