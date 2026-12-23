//! Read locked crates.io and git dependency entries from Cargo.lock.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::json::JsonWriter;
use crate::toml::{self, TomlValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedCrate {
    pub name: String,
    pub version: String,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedGitCrate {
    pub name: String,
    pub version: String,
    pub url: String,
    pub rev: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockedSources {
    pub crates: Vec<LockedCrate>,
    pub git_crates: Vec<LockedGitCrate>,
}

const DISALLOWED_CONFIG_KEYS: &[&str] = &["include", "source", "registries", "registry", "http"];
const ALLOWED_NET_CONFIG_KEYS: &[&str] = &["git-fetch-with-cli", "offline", "retry"];
const DISALLOWED_ENV_PREFIXES: &[&str] = &["CARGO_REGISTRIES_", "CARGO_HTTP_", "CARGO_SOURCE_"];
const ALLOWED_NET_ENV_VARS: &[&str] = &[
    "CARGO_NET_GIT_FETCH_WITH_CLI",
    "CARGO_NET_OFFLINE",
    "CARGO_NET_RETRY",
];

pub(crate) fn config_disallows_crates_io(settings: &BTreeMap<String, TomlValue>) -> bool {
    if DISALLOWED_CONFIG_KEYS
        .iter()
        .any(|k| settings.contains_key(*k))
    {
        return true;
    }
    if let Some(net) = settings.get("net") {
        let Some(table) = net.as_table() else {
            return true;
        };
        if table
            .keys()
            .any(|k| !ALLOWED_NET_CONFIG_KEYS.contains(&k.as_str()))
        {
            return true;
        }
    }
    false
}

pub(crate) fn env_disallows_crates_io<I, K>(vars: I) -> bool
where
    I: IntoIterator<Item = K>,
    K: AsRef<str>,
{
    vars.into_iter().any(|k| {
        let k = k.as_ref();
        DISALLOWED_ENV_PREFIXES.iter().any(|p| k.starts_with(p))
            || (k.starts_with("CARGO_NET_") && !ALLOWED_NET_ENV_VARS.contains(&k))
    })
}

/// Cargo config directories from `cwd` up through `source`, plus Cargo home and `/.cargo`.
pub(crate) fn cargo_config_dirs(source: &Path, cwd: &Path, cargo_home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if cwd.starts_with(source) {
        let mut cur = Some(cwd);
        while let Some(dir) = cur {
            push_unique(dir.join(".cargo"));
            if dir == source {
                break;
            }
            cur = dir.parent();
        }
    }
    push_unique(source.join(".cargo"));
    push_unique(cargo_home.to_path_buf());
    push_unique(PathBuf::from("/.cargo"));
    dirs
}

pub(crate) fn discover_sysroot() -> Option<PathBuf> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc).arg("--print=sysroot").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

pub(crate) fn sysroot_lock_path(sysroot: &Path) -> PathBuf {
    sysroot.join("lib/rustlib/src/rust/library/Cargo.lock")
}

pub(crate) fn config_uses_build_std(source: &Path, cwd: &Path, cargo_home: &Path) -> bool {
    if env::var_os("CARGO_UNSTABLE_BUILD_STD").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    for dir in cargo_config_dirs(source, cwd, cargo_home) {
        for name in ["config", "config.toml"] {
            let cfg = dir.join(name);
            if cfg.is_file() {
                if let Ok(text) = fs::read_to_string(&cfg) {
                    if let Ok(settings) = toml::parse(&text) {
                        if settings
                            .get("unstable")
                            .and_then(TomlValue::as_table)
                            .is_some_and(|t| t.contains_key("build-std"))
                        {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn config_and_env_allow_crates_io(source: &Path, cwd: &Path, cargo_home: &Path) -> bool {
    for dir in cargo_config_dirs(source, cwd, cargo_home) {
        for name in ["config", "config.toml"] {
            let cfg = dir.join(name);
            if cfg.is_file() {
                let Ok(text) = fs::read_to_string(&cfg) else {
                    return false;
                };
                let Ok(settings) = toml::parse(&text) else {
                    return false;
                };
                if config_disallows_crates_io(&settings) {
                    return false;
                }
            }
        }
    }
    !env_disallows_crates_io(env::vars().map(|(k, _)| k))
}

pub fn locked_crates() -> Vec<LockedCrate> {
    let source = Path::new("/src");
    let cwd = env::current_dir().unwrap_or_else(|_| source.to_path_buf());
    let cargo_home =
        PathBuf::from(env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string()));
    let sysroot = config_uses_build_std(source, &cwd, &cargo_home)
        .then(discover_sysroot)
        .flatten();
    locked_sources_with_sysroot(source, &cwd, &cargo_home, sysroot.as_deref()).crates
}

fn parse_lockfile(lock_path: &Path, allow_crates_io: bool, out: &mut LockedSources, seen: &mut BTreeSet<(String, String)>) {
    let Ok(lock_text) = fs::read_to_string(lock_path) else {
        return;
    };
    let Ok(parsed) = toml::parse(&lock_text) else {
        return;
    };
    let Some(packages) = parsed.get("package").and_then(TomlValue::as_array) else {
        return;
    };
    for pkg in packages {
        let Some(src) = pkg.get("source").and_then(TomlValue::as_str) else {
            continue;
        };
        let name = pkg.get("name").and_then(TomlValue::as_str).unwrap_or("");
        let version = pkg.get("version").and_then(TomlValue::as_str).unwrap_or("");
        if !is_valid_name(name) || !is_valid_version(version) {
            continue;
        }
        if src == "registry+https://github.com/rust-lang/crates.io-index" {
            if !allow_crates_io {
                continue;
            }
            let checksum = pkg.get("checksum").and_then(TomlValue::as_str).unwrap_or("");
            if is_valid_sha256(checksum) && seen.insert((name.to_string(), version.to_string())) {
                out.crates.push(LockedCrate {
                    name: name.to_string(),
                    version: version.to_string(),
                    checksum: checksum.to_string(),
                });
            }
        } else if let Some(rest) = src.strip_prefix("git+") {
            if let Some((url, rev)) = rest.split_once('#') {
                if !url.is_empty() && is_valid_git_rev(rev) {
                    out.git_crates.push(LockedGitCrate {
                        name: name.to_string(),
                        version: version.to_string(),
                        url: url.to_string(),
                        rev: rev.to_string(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
pub fn locked_sources_in(source: &Path, cargo_home: &Path) -> LockedSources {
    locked_sources_with_sysroot(source, source, cargo_home, None)
}

pub fn locked_sources_with_sysroot(
    source: &Path,
    cwd: &Path,
    cargo_home: &Path,
    sysroot: Option<&Path>,
) -> LockedSources {
    let allow_crates_io = config_and_env_allow_crates_io(source, cwd, cargo_home);
    let mut out = LockedSources::default();
    let mut seen = BTreeSet::new();
    let lock_path = {
        let cwd_lock = cwd.join("Cargo.lock");
        if cwd != source && cwd_lock.is_file() {
            cwd_lock
        } else {
            source.join("Cargo.lock")
        }
    };
    parse_lockfile(&lock_path, allow_crates_io, &mut out, &mut seen);
    if allow_crates_io {
        if let Some(sr) = sysroot {
            parse_lockfile(&sysroot_lock_path(sr), true, &mut out, &mut seen);
        }
    }
    out
}

#[cfg(test)]
pub fn locked_crates_in(source: &Path, cargo_home: &Path) -> Vec<LockedCrate> {
    locked_sources_in(source, cargo_home).crates
}

pub fn print_locked_crates_json() {
    let crates = locked_crates();
    let mut w = JsonWriter::new();
    w.write_array(&crates, |w, c| {
        w.write_object(|o| {
            o.field_str("checksum", &c.checksum);
            o.field_str("name", &c.name);
            o.field_str("version", &c.version);
        });
    });
    println!("{}", w.into_string());
}

fn is_valid_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_version(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_git_rev(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
