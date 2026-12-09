//! Read checksum-keyed crates.io archives from Cargo.lock.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::json::Value;
use crate::toml::{self, TomlValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedCrate {
    pub name: String,
    pub version: String,
    pub checksum: String,
}

const DISALLOWED_CONFIG_KEYS: &[&str] = &["include", "source", "registries", "registry", "http", "net"];
const DISALLOWED_ENV_PREFIXES: &[&str] = &["CARGO_REGISTRIES_", "CARGO_HTTP_", "CARGO_NET_", "CARGO_SOURCE_"];

pub fn locked_crates() -> Vec<LockedCrate> {
    locked_crates_in(
        Path::new("/src"),
        &PathBuf::from(env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string())),
    )
}

pub fn locked_crates_in(source: &Path, cargo_home: &Path) -> Vec<LockedCrate> {
    for dir in [source.join(".cargo"), cargo_home.to_path_buf(), PathBuf::from("/.cargo")] {
        for name in ["config", "config.toml"] {
            let cfg = dir.join(name);
            if cfg.is_file() {
                let Ok(text) = fs::read_to_string(&cfg) else {
                    return Vec::new();
                };
                let Ok(settings) = toml::parse(&text) else {
                    return Vec::new();
                };
                if DISALLOWED_CONFIG_KEYS.iter().any(|k| settings.contains_key(*k)) {
                    return Vec::new();
                }
            }
        }
    }
    if env::vars().any(|(k, _)| DISALLOWED_ENV_PREFIXES.iter().any(|p| k.starts_with(p))) {
        return Vec::new();
    }
    let Ok(lock_text) = fs::read_to_string(source.join("Cargo.lock")) else {
        return Vec::new();
    };
    let Ok(parsed) = toml::parse(&lock_text) else {
        return Vec::new();
    };
    let Some(packages) = parsed.get("package").and_then(TomlValue::as_array) else {
        return Vec::new();
    };
    let mut crates = Vec::new();
    for pkg in packages {
        if pkg.get("source").and_then(TomlValue::as_str)
            != Some("registry+https://github.com/rust-lang/crates.io-index")
        {
            continue;
        }
        let name = pkg.get("name").and_then(TomlValue::as_str).unwrap_or("");
        let version = pkg.get("version").and_then(TomlValue::as_str).unwrap_or("");
        let checksum = pkg.get("checksum").and_then(TomlValue::as_str).unwrap_or("");
        if is_valid_name(name) && is_valid_version(version) && is_valid_sha256(checksum) {
            crates.push(LockedCrate {
                name: name.to_string(),
                version: version.to_string(),
                checksum: checksum.to_string(),
            });
        }
    }
    crates
}

pub fn print_locked_crates_json() {
    let items: Vec<Value> = locked_crates()
        .into_iter()
        .map(|c| {
            let mut m = BTreeMap::new();
            m.insert("checksum".to_string(), Value::Str(c.checksum));
            m.insert("name".to_string(), Value::Str(c.name));
            m.insert("version".to_string(), Value::Str(c.version));
            Value::Object(m)
        })
        .collect();
    println!("{}", Value::Array(items).to_json_string());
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
