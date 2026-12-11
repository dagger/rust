//! Read locked crates.io and git dependency entries from Cargo.lock.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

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

fn config_and_env_allow_crates_io(source: &Path, cargo_home: &Path) -> bool {
    for dir in [
        source.join(".cargo"),
        cargo_home.to_path_buf(),
        PathBuf::from("/.cargo"),
    ] {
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
    locked_crates_in(
        Path::new("/src"),
        &PathBuf::from(env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string())),
    )
}

pub fn locked_sources_in(source: &Path, cargo_home: &Path) -> LockedSources {
    let allow_crates_io = config_and_env_allow_crates_io(source, cargo_home);
    let Ok(lock_text) = fs::read_to_string(source.join("Cargo.lock")) else {
        return LockedSources::default();
    };
    let Ok(parsed) = toml::parse(&lock_text) else {
        return LockedSources::default();
    };
    let Some(packages) = parsed.get("package").and_then(TomlValue::as_array) else {
        return LockedSources::default();
    };
    let mut out = LockedSources::default();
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
            if is_valid_sha256(checksum) {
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
    out
}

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
