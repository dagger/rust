//! Check whether the planning source view covers the inputs of build scripts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use crate::json::Value;
use crate::package_files::norm_path;

pub const DEFAULT_SOURCE: &str = "/src";
pub const DEFAULT_VIEW: &str = "/view/files";

pub struct CompiledUnit {
    pub package_dir: PathBuf,
    pub inputs: Option<Vec<PathBuf>>,
    pub failed: bool,
}

pub struct Paths<'a> {
    pub source: &'a Path,
    pub view: &'a Path,
}

impl Default for Paths<'static> {
    fn default() -> Self {
        Paths {
            source: Path::new(DEFAULT_SOURCE),
            view: Path::new(DEFAULT_VIEW),
        }
    }
}

impl Paths<'_> {
    fn viewed(&self, path: &Path) -> bool {
        path.strip_prefix(self.source)
            .is_ok_and(|rel| self.view.join(rel).is_file())
    }

    fn resolve_path(&self, path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| norm_path(path))
    }

    /// Patterns for the Rust files under `path` that the view lacks, or `None`
    /// when `path` or a symlink under it escapes `source`.
    pub fn lacking(&self, path: &Path, package: bool) -> Option<Vec<String>> {
        let mut patterns = Vec::new();
        let mut missing = false;
        let mut seen = BTreeSet::new();
        let mut roots = VecDeque::from([path.to_path_buf()]);

        while let Some(raw_root) = roots.pop_front() {
            let root = self.resolve_path(&raw_root);
            let name = root.strip_prefix(self.source).ok()?;
            if seen.contains(&root) {
                continue;
            }
            if !root.is_dir() {
                if is_rs_file(&root) && !self.viewed(&root) {
                    missing = true;
                    patterns.push(format!("!{}", to_posix(name)));
                }
                continue;
            }
            if root == self.source {
                patterns.push("!**/*.rs".to_string());
            } else {
                patterns.push(format!("!{}/**/*.rs", to_posix(name)));
            }
            let mut pending = vec![root];
            while let Some(directory) = pending.pop() {
                seen.insert(directory.clone());
                let Ok(rd) = fs::read_dir(&directory) else {
                    continue;
                };
                let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                entries.sort();
                for entry in entries {
                    if is_symlink(&entry) {
                        roots.push_back(entry);
                    } else if !entry.is_dir() {
                        if is_rs_file(&entry) && !self.viewed(&entry) {
                            missing = true;
                        }
                    } else if package && entry.join("Cargo.toml").is_file() {
                        if let Ok(rel) = entry.strip_prefix(self.source) {
                            patterns.push(format!("{}/**/*.rs", to_posix(rel)));
                        }
                    } else {
                        pending.push(entry);
                    }
                }
            }
        }
        Some(if missing { patterns } else { Vec::new() })
    }

    pub fn stubs_read(&self, units: &[CompiledUnit]) -> Vec<String> {
        let mut sorted: Vec<&CompiledUnit> = units.iter().collect();
        sorted.sort_by_key(|u| u.package_dir.components().count());
        let mut packages = Vec::new();
        let mut files = BTreeSet::new();
        for unit in sorted {
            let mut stubs = BTreeSet::new();
            if let Some(paths) = &unit.inputs {
                for path in paths {
                    if is_rs_file(path) && path.is_file() && !self.viewed(path) {
                        if let Ok(rel) = path.strip_prefix(self.source) {
                            stubs.insert(format!("!{}", to_posix(rel)));
                        }
                    }
                }
            }
            files.extend(stubs.iter().cloned());
            if unit.failed && stubs.is_empty() {
                let lack = unit
                    .package_dir
                    .starts_with(self.source)
                    .then(|| self.lacking(&unit.package_dir, true))
                    .flatten();
                match lack {
                    Some(l) if !l.is_empty() => packages.extend(l),
                    _ => return Vec::new(),
                }
            }
        }
        packages.extend(files);
        packages
    }

    pub fn required_sources(&self, packages: &[PathBuf]) -> Option<Vec<String>> {
        let mut sorted = packages.to_vec();
        sorted.sort_by_key(|p| p.components().count());
        let mut named = Vec::new();
        for package in sorted {
            named.extend(self.lacking(&package, true)?);
        }
        Some(named)
    }

    fn supplied(&self, path: &Path) -> bool {
        self.lacking(path, false).is_some_and(|v| v.is_empty())
    }

    fn compiler_inputs(&self, artifact: &Value) -> bool {
        let Some(script_str) = artifact
            .get("target")
            .and_then(|t| t.get("src_path"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        let script = PathBuf::from(script_str);
        let Some(manifest_str) = artifact.get("manifest_path").and_then(Value::as_str) else {
            return false;
        };
        let manifest_dir = Path::new(manifest_str)
            .parent()
            .unwrap_or_else(|| Path::new("/"));
        let Some(filenames) = artifact.get("filenames").and_then(Value::as_array) else {
            return false;
        };
        for depfile in artifact_depfiles(filenames) {
            let Some(inputs) = dep_inputs(&depfile) else {
                return false;
            };
            for cwd in [self.source, manifest_dir] {
                let paths: Vec<PathBuf> = inputs
                    .iter()
                    .map(|name| self.resolve_path(&cwd.join(name)))
                    .collect();
                if paths.iter().any(|p| p == &script)
                    && paths
                        .iter()
                        .filter(|p| p.starts_with(self.source))
                        .all(|p| self.supplied(p))
                {
                    return true;
                }
            }
        }
        false
    }

    fn runtime_lacking(&self, message: &Value, manifest: &Path) -> Option<Vec<String>> {
        let mut declared = false;
        let mut named = Vec::new();
        let pkg_dir = manifest.parent().unwrap_or_else(|| Path::new("/"));
        for (key, value) in rerun_directives(message) {
            if key == "rerun-if-changed" {
                if value.is_empty() {
                    return None;
                }
                named.extend(self.lacking(&pkg_dir.join(&value), false)?);
                declared = true;
            } else if key == "rerun-if-env-changed" {
                declared = true;
            }
        }
        if declared {
            Some(named)
        } else {
            self.lacking(pkg_dir, true)
        }
    }

    pub fn needs_source(&self, messages: &[Value]) -> Option<(String, Option<Vec<String>>)> {
        let mut scripts = BTreeMap::new();
        for msg in messages {
            let Some((manifest, target)) = custom_build_artifact(msg) else {
                continue;
            };
            if manifest.starts_with(self.source) && !self.compiler_inputs(msg) {
                let src = target
                    .get("src_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return Some((src, None));
            }
            if let Some(pid) = msg.get("package_id").and_then(Value::as_str) {
                scripts.insert(pid.to_string(), manifest);
            }
        }
        let mut found: Option<String> = None;
        let mut named = Vec::new();
        for msg in messages {
            if msg.get("reason").and_then(Value::as_str) != Some("build-script-executed") {
                continue;
            }
            let Some(pid) = msg.get("package_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(manifest) = scripts.get(pid) else {
                continue;
            };
            if manifest.starts_with(self.source) {
                match self.runtime_lacking(msg, manifest) {
                    None => return Some((manifest.to_string_lossy().into_owned(), None)),
                    Some(lack) if !lack.is_empty() => {
                        if found.is_none() {
                            found = Some(manifest.to_string_lossy().into_owned());
                        }
                        named.extend(lack);
                    }
                    _ => {}
                }
            } else {
                let pkg_dir = manifest.parent().unwrap_or_else(|| Path::new("/"));
                for (key, value) in rerun_directives(msg) {
                    if key == "rerun-if-changed"
                        && self.resolve_path(&pkg_dir.join(&value)).starts_with(self.source)
                    {
                        return Some((manifest.to_string_lossy().into_owned(), None));
                    }
                }
            }
        }
        if named.is_empty() {
            None
        } else {
            Some((found.unwrap_or_default(), Some(named)))
        }
    }

    fn norm_under_source(&self, path: &Path) -> Option<String> {
        let norm = norm_path(path);
        let rel = norm.strip_prefix(self.source).ok()?;
        let s = to_posix(rel);
        Some(if s == "." { String::new() } else { s })
    }

    fn nested_packages(&self, directory: &Path) -> Vec<String> {
        let mut found = Vec::new();
        if !directory.is_dir() {
            return found;
        }
        let mut pending = vec![directory.to_path_buf()];
        while let Some(cur) = pending.pop() {
            let Ok(rd) = fs::read_dir(&cur) else {
                continue;
            };
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for entry in entries {
                if is_symlink(&entry) || !entry.is_dir() {
                    continue;
                }
                if entry.join("Cargo.toml").is_file() {
                    if let Ok(rel) = entry.strip_prefix(self.source) {
                        found.push(to_posix(rel));
                    }
                } else {
                    pending.push(entry);
                }
            }
        }
        found.sort();
        found
    }

    /// Patterns for workspace files (Rust or non-Rust) that a narrow planning
    /// pass lacked, or `None` when only the full source tree will do.
    pub fn narrow_needed(
        &self,
        messages: &[Value],
        trace_file: Option<&Path>,
        named_file: &Path,
        failed: bool,
    ) -> Option<Vec<String>> {
        let mut collector = NarrowCollector {
            paths: self,
            coverage: CoverageSet::from_file(named_file),
            dir_patterns: Vec::new(),
            file_patterns: Vec::new(),
            seen_out: BTreeSet::new(),
        };

        let traced_scripts = match trace_file {
            Some(tf) if tf.is_file() => collector.ingest_trace_file(tf)?,
            _ => Vec::new(),
        };

        if failed {
            if !collector.ingest_failed_scripts(&traced_scripts) {
                return None;
            }
            return Some(collector.into_patterns());
        }

        if !collector.ingest_build_messages(messages) {
            return None;
        }
        Some(collector.into_patterns())
    }
}

struct CoverageSet {
    already: BTreeSet<String>,
    inc_files: BTreeSet<String>,
    inc_dirs: BTreeSet<String>,
    inc_rs_dirs: BTreeSet<String>,
    exc_dirs: BTreeSet<String>,
}

impl CoverageSet {
    fn from_file(named_file: &Path) -> Self {
        let mut set = Self {
            already: BTreeSet::new(),
            inc_files: BTreeSet::new(),
            inc_dirs: BTreeSet::new(),
            inc_rs_dirs: BTreeSet::new(),
            exc_dirs: BTreeSet::new(),
        };
        let text = fs::read_to_string(named_file).unwrap_or_default();
        for pat in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            set.already.insert(pat.to_string());
            if let Some(body) = pat.strip_prefix('!') {
                if let Some(d) = body.strip_suffix("/**/*.rs") {
                    set.inc_rs_dirs.insert(d.to_string());
                } else if body == "**/*.rs" {
                    set.inc_rs_dirs.insert(String::new());
                } else if let Some(d) = body.strip_suffix("/**") {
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
        let in_inc_dir = self.inc_dirs.contains("")
            || self.inc_dirs.iter().any(|d| path_in_dir(rel, d));
        if is_dir {
            return in_inc_dir;
        }
        if self.inc_files.contains(rel) || in_inc_dir {
            return true;
        }
        rel.ends_with(".rs")
            && (self.inc_rs_dirs.contains("")
                || self
                    .inc_rs_dirs
                    .iter()
                    .any(|d| rel.starts_with(d.as_str()) && rel.as_bytes().get(d.len()) == Some(&b'/')))
    }
}

struct NarrowCollector<'a> {
    paths: &'a Paths<'a>,
    coverage: CoverageSet,
    dir_patterns: Vec<String>,
    file_patterns: Vec<String>,
    seen_out: BTreeSet<String>,
}

impl NarrowCollector<'_> {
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

    fn require_dir(&mut self, rel: &str, package: bool) -> bool {
        if rel.is_empty() {
            return false;
        }
        if !self.coverage.is_covered(rel, true) {
            self.emit(format!("!{rel}/**"), true);
            if package {
                for nested in self.paths.nested_packages(&self.paths.source.join(rel)) {
                    self.emit(format!("{nested}/**"), true);
                }
            }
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
        let view_p = self.paths.view.join(rel);
        let src_p = self.paths.source.join(rel);
        let view_sym = is_symlink(&view_p);
        let src_sym = is_symlink(&src_p);
        if view_sym || src_sym {
            let link_src = if view_sym { &view_p } else { &src_p };
            let Ok(raw_target) = fs::read_link(link_src) else {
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
            if !self.coverage.is_covered(rel, false) && !view_sym {
                self.emit(format!("!{rel}"), false);
            }
            return self.require_path(&target_rel, depth + 1);
        }
        if view_p.is_file() {
            return true;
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
        // Negative probe (ENOENT): include both file and directory globs so
        // creating either at this path invalidates the planning view.
        if !self.coverage.is_covered(rel, false) {
            self.emit(format!("!{rel}"), false);
        }
        if !self.coverage.is_covered(rel, true) {
            self.emit(format!("!{rel}/**"), true);
        }
        true
    }

    fn require_rerun_value(&mut self, manifest_dir: &Path, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        let Some(rel) = self.paths.norm_under_source(&manifest_dir.join(value)) else {
            return false;
        };
        if rel.is_empty() {
            return false;
        }
        let src_p = self.paths.source.join(&rel);
        let view_p = self.paths.view.join(&rel);
        if src_p.is_dir() || value.ends_with('/') {
            return self.require_dir(&rel, false);
        }
        if view_p.is_file() && !is_symlink(&view_p) {
            return true;
        }
        self.require_path(&rel, 0)
    }

    fn ingest_trace_file(&mut self, trace_file: &Path) -> Option<Vec<(String, String)>> {
        let mut traced_scripts = Vec::new();
        let bytes = fs::read(trace_file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            if line == "UNSUPPORTED" {
                return None;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "SCRIPT" if parts.len() == 3 => {
                    traced_scripts.push((parts[1].to_string(), parts[2].to_string()));
                }
                "DIR" if parts.len() == 2 => {
                    let rel = self.paths.norm_under_source(Path::new(parts[1]))?;
                    if !self.require_dir(&rel, false) {
                        return None;
                    }
                }
                "PATH" if parts.len() == 2 => {
                    if let Some(rel) = self.paths.norm_under_source(Path::new(parts[1])) {
                        if !self.require_path(&rel, 0) {
                            return None;
                        }
                    }
                }
                _ => {}
            }
        }
        Some(traced_scripts)
    }

    fn ingest_failed_scripts(&mut self, traced_scripts: &[(String, String)]) -> bool {
        for (manifest_dir, out_dir) in traced_scripts {
            let mdir = Path::new(manifest_dir);
            if !mdir.starts_with(self.paths.source) {
                continue;
            }
            let Some(stdout) = script_stdout_file(out_dir) else {
                continue;
            };
            for (key, value) in read_directives_file(&stdout) {
                if key == "rerun-if-changed" && !self.require_rerun_value(mdir, &value) {
                    return false;
                }
            }
        }
        true
    }

    fn ingest_custom_build_depfile(&mut self, msg: &Value, manifest: &Path, target: &Value) -> bool {
        let Some(script_str) = target.get("src_path").and_then(Value::as_str) else {
            return false;
        };
        let script = PathBuf::from(script_str);
        let manifest_dir = manifest.parent().unwrap_or_else(|| Path::new("/"));
        let Some(filenames) = msg.get("filenames").and_then(Value::as_array) else {
            return false;
        };
        for depfile in artifact_depfiles(filenames) {
            let Some(inputs) = dep_inputs(&depfile) else {
                return false;
            };
            for cwd in [self.paths.source, manifest_dir] {
                let paths: Vec<PathBuf> = inputs
                    .iter()
                    .map(|name| norm_path(&cwd.join(name)))
                    .collect();
                if paths.iter().any(|p| p == &script) {
                    for p in &paths {
                        if let Some(rel) = self.paths.norm_under_source(p) {
                            if !self.require_path(&rel, 0) {
                                return false;
                            }
                        }
                    }
                    return true;
                }
            }
        }
        false
    }

    fn ingest_build_messages(&mut self, messages: &[Value]) -> bool {
        let mut scripts = BTreeMap::new();
        for msg in messages {
            let Some((manifest, target)) = custom_build_artifact(msg) else {
                continue;
            };
            if manifest.starts_with(self.paths.source)
                && !self.ingest_custom_build_depfile(msg, &manifest, target)
            {
                return false;
            }
            if let Some(pid) = msg.get("package_id").and_then(Value::as_str) {
                scripts.insert(pid.to_string(), manifest);
            }
        }

        for msg in messages {
            if msg.get("reason").and_then(Value::as_str) != Some("build-script-executed") {
                continue;
            }
            let Some(pid) = msg.get("package_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(manifest) = scripts.get(pid) else {
                continue;
            };
            let pkg_dir = manifest.parent().unwrap_or_else(|| Path::new("/"));
            if manifest.starts_with(self.paths.source) {
                let mut declared = false;
                for (key, value) in rerun_directives(msg) {
                    if key == "rerun-if-changed" {
                        if !self.require_rerun_value(pkg_dir, &value) {
                            return false;
                        }
                        declared = true;
                    } else if key == "rerun-if-env-changed" {
                        declared = true;
                    }
                }
                if !declared {
                    let Some(pkg_rel) = self.paths.norm_under_source(pkg_dir) else {
                        return false;
                    };
                    if !self.require_dir(&pkg_rel, true) {
                        return false;
                    }
                }
            } else {
                for (key, value) in rerun_directives(msg) {
                    if key == "rerun-if-changed"
                        && !value.is_empty()
                        && self.paths.resolve_path(&pkg_dir.join(&value)).starts_with(self.paths.source)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn into_patterns(mut self) -> Vec<String> {
        self.dir_patterns.extend(self.file_patterns);
        self.dir_patterns
    }
}

fn custom_build_artifact(msg: &Value) -> Option<(PathBuf, &Value)> {
    if msg.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
        return None;
    }
    let target = msg.get("target")?;
    let is_custom = target
        .get("kind")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("custom-build")));
    if !is_custom {
        return None;
    }
    let manifest = PathBuf::from(msg.get("manifest_path").and_then(Value::as_str)?);
    Some((manifest, target))
}

fn artifact_depfiles(filenames: &[Value]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for val in filenames {
        let Some(parent) = val.as_str().and_then(|s| Path::new(s).parent()) else {
            continue;
        };
        let Ok(rd) = fs::read_dir(parent) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("d") {
                out.push(p);
            }
        }
    }
    out
}

fn script_stdout_file(out_dir: &str) -> Option<PathBuf> {
    let out_parent = Path::new(out_dir).parent()?;
    [out_parent.join("run/stdout"), out_parent.join("output")]
        .into_iter()
        .find(|p| p.is_file())
}

pub fn dep_inputs(depfile: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(depfile).ok()?;
    let mut inputs = Vec::new();
    for line in text.lines() {
        if let Some(name) = line.strip_suffix(':') {
            if !line.starts_with('#') {
                if name.contains('\\') {
                    return None;
                }
                inputs.push(name.to_string());
            }
        }
    }
    Some(inputs)
}

pub fn rerun_directives(message: &Value) -> Vec<(String, String)> {
    let Some(out_dir) = message.get("out_dir").and_then(Value::as_str) else {
        return Vec::new();
    };
    match script_stdout_file(out_dir) {
        Some(path) => read_directives_file(&path),
        None => Vec::new(),
    }
}

fn read_directives_file(path: &Path) -> Vec<(String, String)> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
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

fn is_rs_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("rs")
}

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}
