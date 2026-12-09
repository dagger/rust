//! Check whether the planning source view covers the inputs of build scripts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use crate::json::Value;
use crate::package_files::norm_path;

pub const DEFAULT_SOURCE: &str = "/src";
pub const DEFAULT_VIEW: &str = "/view/files";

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

impl<'a> Paths<'a> {
    fn viewed(&self, path: &Path) -> bool {
        match path.strip_prefix(self.source) {
            Ok(rel) => self.view.join(rel).is_file(),
            Err(_) => false,
        }
    }

    fn resolve_path(&self, path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| norm_path(path))
    }

    /// Patterns for the Rust files under `path` that the view lacks.
    /// None when the path or a symlink under it escapes `source`.
    pub fn lacking(&self, path: &Path, package: bool) -> Option<Vec<String>> {
        let mut patterns = Vec::new();
        let mut missing = false;
        let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
        let mut roots: VecDeque<PathBuf> = VecDeque::new();
        roots.push_back(path.to_path_buf());

        while let Some(raw_root) = roots.pop_front() {
            let root = self.resolve_path(&raw_root);
            let name = root.strip_prefix(self.source).ok()?;
            if seen.contains(&root) {
                continue;
            }
            if !root.is_dir() {
                if root.extension().and_then(|e| e.to_str()) == Some("rs") && !self.viewed(&root) {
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
                    let is_sym = fs::symlink_metadata(&entry)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false);
                    if is_sym {
                        roots.push_back(entry);
                    } else if !entry.is_dir() {
                        if entry.extension().and_then(|e| e.to_str()) == Some("rs")
                            && !self.viewed(&entry)
                        {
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

    pub fn stubs_read(&self, units: &[(PathBuf, Option<Vec<PathBuf>>, bool)]) -> Vec<String> {
        let mut sorted: Vec<_> = units.iter().collect();
        sorted.sort_by_key(|(pkg, _, _)| pkg.components().count());
        let mut packages = Vec::new();
        let mut files: BTreeSet<String> = BTreeSet::new();
        for (package, read, failed) in sorted {
            let mut stubs: BTreeSet<String> = BTreeSet::new();
            if let Some(paths) = read {
                for path in paths {
                    if path.extension().and_then(|e| e.to_str()) == Some("rs")
                        && path.is_file()
                        && !self.viewed(path)
                    {
                        if let Ok(rel) = path.strip_prefix(self.source) {
                            stubs.insert(format!("!{}", to_posix(rel)));
                        }
                    }
                }
            }
            files.extend(stubs.iter().cloned());
            if *failed && stubs.is_empty() {
                let lack = if package.starts_with(self.source) {
                    self.lacking(package, true)
                } else {
                    None
                };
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
            let lack = self.lacking(&package, true)?;
            named.extend(lack);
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
        for out_val in filenames {
            let Some(out_str) = out_val.as_str() else {
                continue;
            };
            let Some(parent) = Path::new(out_str).parent() else {
                continue;
            };
            let Ok(rd) = fs::read_dir(parent) else {
                continue;
            };
            for entry in rd.flatten() {
                let depfile = entry.path();
                if depfile.extension().and_then(|e| e.to_str()) != Some("d") {
                    continue;
                }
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
                let lack = self.lacking(&pkg_dir.join(&value), false)?;
                named.extend(lack);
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
        let mut scripts: BTreeMap<String, PathBuf> = BTreeMap::new();
        for msg in messages {
            if msg.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
                continue;
            }
            let Some(target) = msg.get("target") else {
                continue;
            };
            let Some(manifest_str) = msg.get("manifest_path").and_then(Value::as_str) else {
                continue;
            };
            let manifest = PathBuf::from(manifest_str);
            let is_custom = target
                .get("kind")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("custom-build")));
            if is_custom {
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
        }
        let mut found: Option<String> = None;
        let mut named: Vec<String> = Vec::new();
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
        if s == "." {
            Some(String::new())
        } else {
            Some(s)
        }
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
                let is_sym = fs::symlink_metadata(&entry)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_sym || !entry.is_dir() {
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
    /// pass lacked, or None when only the full source tree will do.
    pub fn narrow_needed(
        &self,
        messages: &[Value],
        trace_file: Option<&Path>,
        named_file: &Path,
        failed: bool,
    ) -> Option<Vec<String>> {
        let already_lines: Vec<String> = fs::read_to_string(named_file)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        let already_set: BTreeSet<String> = already_lines.iter().cloned().collect();
        let mut inc_files: BTreeSet<String> = BTreeSet::new();
        let mut inc_dirs: BTreeSet<String> = BTreeSet::new();
        let mut inc_rs_dirs: BTreeSet<String> = BTreeSet::new();
        let mut exc_dirs: BTreeSet<String> = BTreeSet::new();
        for pat in &already_lines {
            if let Some(body) = pat.strip_prefix('!') {
                if let Some(d) = body.strip_suffix("/**/*.rs") {
                    inc_rs_dirs.insert(d.to_string());
                } else if body == "**/*.rs" {
                    inc_rs_dirs.insert(String::new());
                } else if let Some(d) = body.strip_suffix("/**") {
                    inc_dirs.insert(d.to_string());
                } else if body == "**" {
                    inc_dirs.insert(String::new());
                } else {
                    inc_files.insert(body.to_string());
                }
            } else if let Some(d) = pat.strip_suffix("/**") {
                exc_dirs.insert(d.to_string());
            }
        }

        let is_excluded = |rel: &str| -> bool {
            exc_dirs
                .iter()
                .any(|d| rel == d || rel.starts_with(&format!("{d}/")))
        };
        let is_covered = |rel: &str, is_dir: bool| -> bool {
            if is_excluded(rel) {
                return false;
            }
            if is_dir {
                return inc_dirs.contains("")
                    || inc_dirs
                        .iter()
                        .any(|d| rel == d || rel.starts_with(&format!("{d}/")));
            }
            if inc_files.contains(rel) {
                return true;
            }
            if inc_dirs.contains("")
                || inc_dirs
                    .iter()
                    .any(|d| rel == d || rel.starts_with(&format!("{d}/")))
            {
                return true;
            }
            if rel.ends_with(".rs")
                && (inc_rs_dirs.contains("")
                    || inc_rs_dirs.iter().any(|d| rel.starts_with(&format!("{d}/"))))
            {
                return true;
            }
            false
        };

        let mut dir_patterns: Vec<String> = Vec::new();
        let mut file_patterns: Vec<String> = Vec::new();
        let mut seen_out: BTreeSet<String> = BTreeSet::new();

        let mut emit = |pat: String, is_dir_pat: bool| {
            if already_set.contains(&pat) || seen_out.contains(&pat) {
                return;
            }
            seen_out.insert(pat.clone());
            if is_dir_pat {
                dir_patterns.push(pat);
            } else {
                file_patterns.push(pat);
            }
        };

        let require_dir = |rel: &str,
                           package: bool,
                           emit: &mut dyn FnMut(String, bool)|
         -> bool {
            if rel.is_empty() {
                return false;
            }
            if !is_covered(rel, true) {
                emit(format!("!{rel}/**"), true);
                if package {
                    for nested in self.nested_packages(&self.source.join(rel)) {
                        emit(format!("{nested}/**"), true);
                    }
                }
            }
            true
        };

        #[allow(clippy::too_many_arguments)]
        fn require_path_rec(
            paths: &Paths<'_>,
            rel: &str,
            depth: usize,
            is_covered: &dyn Fn(&str, bool) -> bool,
            emit: &mut dyn FnMut(String, bool),
        ) -> bool {
            if depth > 8 {
                return false;
            }
            if rel.is_empty() {
                return true;
            }
            let view_p = paths.view.join(rel);
            let src_p = paths.source.join(rel);
            let view_sym = fs::symlink_metadata(&view_p)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let src_sym = fs::symlink_metadata(&src_p)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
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
                let Some(target_rel) = paths.norm_under_source(&target_abs) else {
                    return false;
                };
                if !is_covered(rel, false) && !view_sym {
                    emit(format!("!{rel}"), false);
                }
                return require_path_rec(paths, &target_rel, depth + 1, is_covered, emit);
            }
            if view_p.is_file() {
                return true;
            }
            if src_p.is_file() {
                if !is_covered(rel, false) {
                    emit(format!("!{rel}"), false);
                }
                return true;
            }
            if src_p.is_dir() {
                return true;
            }
            if !is_covered(rel, false) {
                emit(format!("!{rel}"), false);
            }
            if !is_covered(rel, true) {
                emit(format!("!{rel}/**"), true);
            }
            true
        }

        let require_rerun_value = |manifest_dir: &Path,
                                   value: &str,
                                   emit: &mut dyn FnMut(String, bool)|
         -> bool {
            if value.is_empty() {
                return false;
            }
            let Some(rel) = self.norm_under_source(&manifest_dir.join(value)) else {
                return false;
            };
            if rel.is_empty() {
                return false;
            }
            let src_p = self.source.join(&rel);
            let view_p = self.view.join(&rel);
            if src_p.is_dir() || value.ends_with('/') {
                return require_dir(&rel, false, emit);
            }
            let view_sym = fs::symlink_metadata(&view_p)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if view_p.is_file() && !view_sym {
                return true;
            }
            require_path_rec(self, &rel, 0, &is_covered, emit)
        };

        let mut traced_scripts: Vec<(String, String)> = Vec::new();
        if let Some(tf) = trace_file {
            if tf.is_file() {
                let bytes = fs::read(tf).unwrap_or_default();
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
                            let Some(rel) = self.norm_under_source(Path::new(parts[1])) else {
                                return None;
                            };
                            if !require_dir(&rel, false, &mut emit) {
                                return None;
                            }
                        }
                        "PATH" if parts.len() == 2 => {
                            if let Some(rel) = self.norm_under_source(Path::new(parts[1])) {
                                if !require_path_rec(self, &rel, 0, &is_covered, &mut emit) {
                                    return None;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if failed {
            for (manifest_dir, out_dir) in &traced_scripts {
                let mdir = Path::new(manifest_dir);
                if !mdir.starts_with(self.source) {
                    continue;
                }
                let Some(out_parent) = Path::new(out_dir).parent() else {
                    continue;
                };
                let stdout = [out_parent.join("run/stdout"), out_parent.join("output")]
                    .into_iter()
                    .find(|p| p.is_file());
                let Some(stdout) = stdout else {
                    continue;
                };
                for (key, value) in read_directives_file(&stdout) {
                    if key == "rerun-if-changed"
                        && !require_rerun_value(mdir, &value, &mut emit)
                    {
                        return None;
                    }
                }
            }
            dir_patterns.extend(file_patterns);
            return Some(dir_patterns);
        }

        let mut scripts: BTreeMap<String, PathBuf> = BTreeMap::new();
        for msg in messages {
            if msg.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
                continue;
            }
            let Some(target) = msg.get("target") else {
                continue;
            };
            let Some(manifest_str) = msg.get("manifest_path").and_then(Value::as_str) else {
                continue;
            };
            let manifest = PathBuf::from(manifest_str);
            let is_custom = target
                .get("kind")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("custom-build")));
            if is_custom {
                if manifest.starts_with(self.source) {
                    let Some(script_str) = target.get("src_path").and_then(Value::as_str) else {
                        return None;
                    };
                    let script = PathBuf::from(script_str);
                    let manifest_dir = manifest.parent().unwrap_or_else(|| Path::new("/"));
                    let mut found_dep = false;
                    if let Some(filenames) = msg.get("filenames").and_then(Value::as_array) {
                        'outer: for out_val in filenames {
                            let Some(out_str) = out_val.as_str() else {
                                continue;
                            };
                            let Some(parent) = Path::new(out_str).parent() else {
                                continue;
                            };
                            let Ok(rd) = fs::read_dir(parent) else {
                                continue;
                            };
                            for entry in rd.flatten() {
                                let depfile = entry.path();
                                if depfile.extension().and_then(|e| e.to_str()) != Some("d") {
                                    continue;
                                }
                                let Some(inputs) = dep_inputs(&depfile) else {
                                    return None;
                                };
                                for cwd in [self.source, manifest_dir] {
                                    let paths: Vec<PathBuf> = inputs
                                        .iter()
                                        .map(|name| norm_path(&cwd.join(name)))
                                        .collect();
                                    if paths.iter().any(|p| p == &script) {
                                        found_dep = true;
                                        for p in &paths {
                                            if let Some(rel) = self.norm_under_source(p) {
                                                if !require_path_rec(
                                                    self,
                                                    &rel,
                                                    0,
                                                    &is_covered,
                                                    &mut emit,
                                                ) {
                                                    return None;
                                                }
                                            }
                                        }
                                        break 'outer;
                                    }
                                }
                            }
                        }
                    }
                    if !found_dep {
                        return None;
                    }
                }
                if let Some(pid) = msg.get("package_id").and_then(Value::as_str) {
                    scripts.insert(pid.to_string(), manifest);
                }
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
            if manifest.starts_with(self.source) {
                let mut declared = false;
                for (key, value) in rerun_directives(msg) {
                    if key == "rerun-if-changed" {
                        if !require_rerun_value(pkg_dir, &value, &mut emit) {
                            return None;
                        }
                        declared = true;
                    } else if key == "rerun-if-env-changed" {
                        declared = true;
                    }
                }
                if !declared {
                    let Some(pkg_rel) = self.norm_under_source(pkg_dir) else {
                        return None;
                    };
                    if !require_dir(&pkg_rel, true, &mut emit) {
                        return None;
                    }
                }
            } else {
                for (key, value) in rerun_directives(msg) {
                    if key == "rerun-if-changed"
                        && !value.is_empty()
                        && self.resolve_path(&pkg_dir.join(&value)).starts_with(self.source)
                    {
                        return None;
                    }
                }
            }
        }

        dir_patterns.extend(file_patterns);
        Some(dir_patterns)
    }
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
    let Some(out_parent) = Path::new(out_dir).parent() else {
        return Vec::new();
    };
    let stdout = [out_parent.join("run/stdout"), out_parent.join("output")]
        .into_iter()
        .find(|p| p.is_file());
    match stdout {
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

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}
