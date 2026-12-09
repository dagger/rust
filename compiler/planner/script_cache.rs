//! Carry the build-script units Cargo built itself from one command's planning to another's.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::json::{self, Value};
use crate::plan::{CommandRecord, DEFAULT_BOOTSTRAP, DEFAULT_SOURCE, DEFAULT_TARGET};
use crate::plan_inputs::rerun_directives;
use crate::toml;

pub fn unit(out: &str, target: &Path) -> Option<PathBuf> {
    let path = Path::new(out);
    if path.file_name().and_then(|n| n.to_str()) != Some("out") {
        return None;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let rel = path.parent()?.strip_prefix(target).ok()?;
    Some(rel.to_path_buf())
}

fn registry_needs_workspace(
    source: &Path,
    manifests: &BTreeMap<String, PathBuf>,
    runs: &[&Value],
) -> bool {
    for manifest in manifests.values() {
        if manifest.starts_with(source) {
            if let Ok(text) = fs::read_to_string(manifest) {
                if let Ok(parsed) = toml::parse(&text) {
                    if parsed
                        .get("package")
                        .and_then(|p| p.get("links"))
                        .is_some()
                    {
                        return true;
                    }
                }
            }
        }
    }
    for message in runs {
        let Some(pid) = message.get("package_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(manifest) = manifests.get(pid) else {
            continue;
        };
        if !manifest.starts_with(source) {
            let pkg_dir = manifest.parent().unwrap_or_else(|| Path::new("/"));
            for (key, value) in rerun_directives(message) {
                if key == "rerun-if-changed" {
                    let resolved = fs::canonicalize(pkg_dir.join(&value))
                        .unwrap_or_else(|_| crate::package_files::norm_path(&pkg_dir.join(&value)));
                    if resolved.starts_with(source) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub fn genuine(records: &Path, target: &Path, source: &Path) -> BTreeMap<String, Option<PathBuf>> {
    if !records.join("cargo-complete").is_file() {
        return BTreeMap::new();
    }
    let Ok(jsonl) = fs::read_to_string(records.join("cargo.jsonl")) else {
        return BTreeMap::new();
    };
    let messages: Vec<Value> = jsonl
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| json::parse(l).ok())
        .collect();
    let scripts: Vec<&Value> = messages
        .iter()
        .filter(|m| {
            m.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
                && m.get("target")
                    .and_then(|t| t.get("kind"))
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|k| k.as_str() == Some("custom-build")))
        })
        .collect();

    let mut commands: BTreeMap<PathBuf, CommandRecord> = BTreeMap::new();
    let mut real: BTreeSet<String> = BTreeSet::new();
    if let Ok(rd) = fs::read_dir(records) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".json.real"))
            {
                let spec_path = PathBuf::from(p.to_string_lossy().trim_end_matches(".real"));
                if let Ok(cmd) = CommandRecord::read(&spec_path) {
                    real.insert(cmd.out().to_string());
                    commands.insert(spec_path, cmd);
                }
            }
        }
    }

    let mut manifests: BTreeMap<String, PathBuf> = BTreeMap::new();
    for m in &scripts {
        let has_real = m
            .get("filenames")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|f| {
                    f.as_str()
                        .and_then(|s| Path::new(s).parent())
                        .is_some_and(|p| real.contains(&p.to_string_lossy().into_owned()))
                })
            });
        if has_real {
            if let (Some(pid), Some(mp)) = (
                m.get("package_id").and_then(Value::as_str),
                m.get("manifest_path").and_then(Value::as_str),
            ) {
                manifests.insert(pid.to_string(), PathBuf::from(mp));
            }
        }
    }

    let runs: Vec<&Value> = messages
        .iter()
        .filter(|m| {
            m.get("reason").and_then(Value::as_str) == Some("build-script-executed")
                && m.get("package_id")
                    .and_then(Value::as_str)
                    .is_some_and(|pid| manifests.contains_key(pid))
        })
        .collect();

    let widening = records.join("needs-source").exists();
    if widening && registry_needs_workspace(source, &manifests, &runs) {
        return BTreeMap::new();
    }

    let mut selected: BTreeMap<String, Option<PathBuf>> = BTreeMap::new();
    for (spec_path, cmd) in &commands {
        if !widening || cmd.external(source) {
            selected.insert(cmd.out().to_string(), Some(spec_path.clone()));
        }
    }
    for m in &runs {
        let Some(pid) = m.get("package_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(out_dir) = m.get("out_dir").and_then(Value::as_str) else {
            continue;
        };
        if !widening || !manifests[pid].starts_with(source) {
            selected.insert(out_dir.to_string(), None);
        }
    }

    selected
        .into_iter()
        .filter(|(out, _)| {
            unit(out, target).is_some_and(|key| target.join(key).join("fingerprint").is_dir())
        })
        .collect()
}

pub fn index(records: &Path, cache: &Path, target: &Path, source: &Path) -> Result<(), String> {
    fs::create_dir_all(cache).map_err(|e| format!("mkdir {}: {e}", cache.display()))?;
    for (out, script) in genuine(records, target, source) {
        let Some(key) = unit(&out, target) else {
            continue;
        };
        let destination = cache.join(key);
        fs::create_dir_all(&destination)
            .map_err(|e| format!("mkdir {}: {e}", destination.display()))?;
        if let Some(spec_path) = script {
            for suffix in ["", ".real"] {
                let src = PathBuf::from(format!("{}{}", spec_path.display(), suffix));
                if let Some(name) = src.file_name() {
                    fs::copy(&src, destination.join(name))
                        .map_err(|e| format!("copy {}: {e}", src.display()))?;
                }
            }
        }
    }
    Ok(())
}

pub fn restore(
    cache: &Path,
    records: &Path,
    previous: &Path,
    target: &Path,
    boot: &Path,
) -> Result<(), String> {
    for name in ["required", "script-runs"] {
        let list_path = boot.join(name);
        let text = fs::read_to_string(&list_path)
            .map_err(|e| format!("read {}: {e}", list_path.display()))?;
        for out in text.lines() {
            let Some(key) = unit(out, target) else {
                continue;
            };
            let saved = cache.join(&key);
            if !saved.is_dir() {
                continue;
            }
            let dest = target.join(&key);
            if dest.exists() {
                continue;
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            let st = Command::new("cp")
                .arg("-a")
                .arg("--reflink=auto")
                .arg(previous.join(&key))
                .arg(&dest)
                .status()
                .map_err(|e| format!("cp script unit: {e}"))?;
            if !st.success() {
                return Err(format!("cp failed restoring {}", key.display()));
            }
            if let Ok(rd) = fs::read_dir(&saved) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains(".json"))
                    {
                        if let Some(fname) = p.file_name() {
                            fs::copy(&p, records.join(fname))
                                .map_err(|e| format!("copy {}: {e}", p.display()))?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn run_cli(args: &[std::ffi::OsString]) -> Result<(), String> {
    let mode = args.first().and_then(|a| a.to_str()).unwrap_or("");
    let records = args.get(1).map(PathBuf::from).ok_or("missing records path")?;
    let cache = args.get(2).map(PathBuf::from).ok_or("missing cache path")?;
    if mode == "index" {
        index(
            &records,
            &cache,
            Path::new(DEFAULT_TARGET),
            Path::new(DEFAULT_SOURCE),
        )
    } else {
        restore(
            &cache,
            &records,
            Path::new("/view/script-target"),
            Path::new(DEFAULT_TARGET),
            Path::new(DEFAULT_BOOTSTRAP),
        )
    }
}
