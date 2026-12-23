//! Turn Cargo's recorded JSON invocations into typed action plans (`plan.json`, `wave.json`, `detached.json`).

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::graph::{self, PathRole, WaveSelection};
use crate::json::{self, ActionSpec, Value};
use crate::package_files::{self, norm_path};
use crate::registry::{self, LockedCrate};
use crate::schema::{
    ArtifactFile, ArtifactInput, CrateRef, DetachedRead, Plan, PrebuiltOutput, ScriptJob, Unit,
    UnitKind, WavePlan,
};
use crate::sha256::{self, Sha256};
use crate::tar;
use crate::toml::{self, TomlValue};

pub const DEFAULT_TARGET: &str = "/t";
pub const DEFAULT_SOURCE: &str = "/src";
pub const DEFAULT_BOOTSTRAP: &str = "/boot";
pub const DEFAULT_ANSWERS: &str = "/answers";
pub const DEFAULT_GIT_ARCHIVES: &str = "/git-archives";

const LAUNCHER: &[&str] = &[
    "CLIPPY_ARGS",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTUP_TOOLCHAIN_SOURCE",
    "RUST_RECURSION_COUNT",
];

const RESERVED_JSON_FILES: &[&str] = &["plan.json", "wave.json", "detached.json"];

#[derive(Debug, Clone)]
pub struct PlanEnv {
    pub target: PathBuf,
    pub source: PathBuf,
    pub cwd: PathBuf,
    pub cargo_home: PathBuf,
    pub sysroot: Option<PathBuf>,
    pub boot: PathBuf,
    pub answers: PathBuf,
    pub git_archives: PathBuf,
}

impl Default for PlanEnv {
    fn default() -> Self {
        let source = PathBuf::from(DEFAULT_SOURCE);
        let cwd = env::current_dir().unwrap_or_else(|_| source.clone());
        PlanEnv {
            target: PathBuf::from(DEFAULT_TARGET),
            source,
            cwd,
            cargo_home: PathBuf::from(
                env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string()),
            ),
            sysroot: registry::discover_sysroot(),
            boot: PathBuf::from(DEFAULT_BOOTSTRAP),
            answers: PathBuf::from(DEFAULT_ANSWERS),
            git_archives: PathBuf::from(DEFAULT_GIT_ARCHIVES),
        }
    }
}

/// Canonical command hash shared with `compiler/replay`:
/// SHA-256 over `"dir\0" + dir + "\0out\0" + out + "\0argv\0" + join(argv, "\0") + "\0env\0" + join(sorted "k=v", "\0")`.
pub fn command_hash(dir: &str, out: &str, spec: &ActionSpec) -> String {
    let mut h = Sha256::new();
    h.update(b"dir\0");
    h.update(dir.as_bytes());
    h.update(b"\0out\0");
    h.update(out.as_bytes());
    h.update(b"\0argv\0");
    for (i, arg) in spec.argv.iter().enumerate() {
        if i > 0 {
            h.update(b"\0");
        }
        h.update(arg.as_bytes());
    }
    h.update(b"\0env\0");
    for (i, (k, v)) in spec.env.iter().enumerate() {
        if i > 0 {
            h.update(b"\0");
        }
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
    }
    h.finish_hex()
}

fn for_each_codegen_opt<'a>(args: &'a [String], mut f: impl FnMut(&'a str)) {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-C" || arg == "--codegen" {
            if let Some(next) = args.get(i + 1) {
                f(next.as_str());
                i += 2;
                continue;
            }
        } else if let Some(rest) = arg.strip_prefix("-C") {
            if !rest.is_empty() {
                f(rest);
            }
        } else if let Some(rest) = arg.strip_prefix("--codegen=") {
            f(rest);
        }
        i += 1;
    }
}

pub fn extract_opt_level(argv: &[String]) -> String {
    let mut level = "";
    for_each_codegen_opt(argv.get(1..).unwrap_or(&[]), |opt| {
        if let Some(val) = opt.strip_prefix("opt-level=") {
            level = val;
        }
    });
    level.to_string()
}

pub fn extract_lto(argv: &[String]) -> bool {
    let mut enabled = false;
    for_each_codegen_opt(argv.get(1..).unwrap_or(&[]), |opt| {
        if opt == "lto" {
            enabled = true;
        } else if let Some(val) = opt.strip_prefix("lto=") {
            match val {
                "fat" | "thin" | "yes" | "true" | "y" => enabled = true,
                "off" | "no" | "false" | "n" => enabled = false,
                _ => {}
            }
        }
    });
    enabled
}

#[derive(Debug, Clone)]
pub struct CommandRecord {
    pub script: PathBuf,
    pub raw_text: String,
    pub spec: ActionSpec,
    flags: BTreeMap<String, Vec<String>>,
}

impl CommandRecord {
    pub fn from_parts(script: PathBuf, spec: ActionSpec, raw_text: String) -> Self {
        let args = spec.argv.get(1..).unwrap_or(&[]);
        let mut flags: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (i, arg) in args.iter().enumerate() {
            if let Some(next) = args.get(i + 1) {
                flags.entry(arg.clone()).or_default().push(next.clone());
            }
            if let Some((flag, val)) = arg.split_once('=') {
                flags
                    .entry(flag.to_string())
                    .or_default()
                    .push(val.to_string());
            }
        }
        CommandRecord {
            script,
            raw_text,
            spec,
            flags,
        }
    }

    pub fn read(path: &Path) -> Result<Self, String> {
        let raw_text =
            fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let spec = ActionSpec::from_json_str(&raw_text)
            .map_err(|e| format!("parse {}: {e}", path.display()))?;
        Ok(Self::from_parts(path.to_path_buf(), spec, raw_text))
    }

    pub fn kind(&self) -> &str {
        &self.spec.kind
    }

    pub fn cwd(&self) -> &Path {
        Path::new(&self.spec.cwd)
    }

    pub fn program(&self) -> &str {
        &self.spec.argv[0]
    }

    pub fn args(&self) -> &[String] {
        self.spec.argv.get(1..).unwrap_or(&[])
    }

    pub fn values(&self, flag: &str) -> &[String] {
        self.flags.get(flag).map_or(&[], Vec::as_slice)
    }

    pub fn out(&self) -> &str {
        self.values("--out-dir")
            .first()
            .map_or("", String::as_str)
    }

    pub fn unit_key(&self) -> String {
        let out = self.out();
        if !out.is_empty() {
            out.to_string()
        } else {
            self.script
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        }
    }

    pub fn package_dir(&self) -> Result<PathBuf, String> {
        self.spec
            .env
            .get("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| format!("missing CARGO_MANIFEST_DIR in {}", self.script.display()))
    }

    pub fn external(&self, source: &Path) -> bool {
        self.package_dir()
            .map(|p| !p.starts_with(source))
            .unwrap_or(true)
    }

    pub fn searches(&self) -> &[String] {
        self.values("-L")
    }

    pub fn externs(&self) -> Vec<String> {
        self.values("--extern")
            .iter()
            .filter_map(|p| p.split_once('=').map(|(_, v)| v.to_string()))
            .collect()
    }

    pub fn links(&self) -> bool {
        if self.kind() == "rustdoc" {
            return true;
        }
        if !self
            .values("--emit")
            .iter()
            .any(|modes| modes.split(',').any(|m| m == "link"))
        {
            return false;
        }
        if self.args().iter().any(|a| a == "--test") {
            return true;
        }
        let types: Vec<&str> = self
            .values("--crate-type")
            .iter()
            .flat_map(|raw| raw.split(','))
            .filter(|ct| !ct.is_empty())
            .collect();
        types.is_empty() || types.iter().any(|ct| *ct != "lib" && *ct != "rlib")
    }
}

#[derive(Debug, Clone)]
pub struct ScriptRun {
    pub command: CommandRecord,
    pub key: String,
}

impl ScriptRun {
    pub fn read(path: &Path) -> Result<Self, String> {
        let command = CommandRecord::read(path)?;
        let key_path = PathBuf::from(format!("{}.key", path.display()));
        let key = fs::read_to_string(&key_path)
            .map_err(|e| format!("read {}: {e}", key_path.display()))?
            .trim()
            .to_string();
        Ok(ScriptRun { command, key })
    }

    pub fn name(&self) -> String {
        self.command
            .script
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn out(&self) -> Result<&str, String> {
        self.command
            .spec
            .env
            .get("OUT_DIR")
            .map(String::as_str)
            .ok_or_else(|| format!("missing OUT_DIR in {}", self.command.script.display()))
    }

    pub fn compiled(&self) -> String {
        Path::new(self.command.program())
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn served(&self) -> bool {
        PathBuf::from(format!("{}.served", self.command.script.display())).exists()
    }

    pub fn answered(&self, answers: &Path) -> bool {
        answers.join(&self.key).is_file()
    }
}

fn sorted_dir_files(dir: &Path, pred: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>, String> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(&pred))
        .collect();
    paths.sort();
    Ok(paths)
}

pub fn load_commands(records: &Path) -> Result<Vec<CommandRecord>, String> {
    sorted_dir_files(records, |n| {
        n.ends_with(".json") && !RESERVED_JSON_FILES.contains(&n)
    })?
    .iter()
    .map(|p| CommandRecord::read(p))
    .collect()
}

pub fn script_runs(records: &Path) -> Result<Vec<ScriptRun>, String> {
    let dir = records.join("scripts");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    sorted_dir_files(&dir, |n| n.ends_with(".json"))?
        .iter()
        .map(|p| ScriptRun::read(p))
        .collect()
}

fn load_messages(records: &Path) -> Result<Vec<Value>, String> {
    let text = fs::read_to_string(records.join("cargo.jsonl"))
        .map_err(|e| format!("read cargo.jsonl: {e}"))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(json::parse)
        .collect()
}

pub fn check_config(env_cfg: &PlanEnv) -> Result<(), String> {
    for directory in registry::cargo_config_dirs(&env_cfg.source, &env_cfg.cwd, &env_cfg.cargo_home)
    {
        let Some(cfg_path) = ["config", "config.toml"]
            .into_iter()
            .map(|n| directory.join(n))
            .find(|p| p.is_file())
        else {
            continue;
        };
        let text = fs::read_to_string(&cfg_path)
            .map_err(|e| format!("read {}: {e}", cfg_path.display()))?;
        let data = toml::parse(&text)?;
        if data.contains_key("include") {
            return Err("Cargo config supplies a compiler or includes another config".to_string());
        }
        if let Some(build) = data.get("build").and_then(TomlValue::as_table) {
            if ["rustc", "rustc-wrapper", "rustc-workspace-wrapper", "rustdoc"]
                .iter()
                .any(|k| build.contains_key(*k))
            {
                return Err(
                    "Cargo config supplies a compiler or includes another config".to_string(),
                );
            }
        }
        if let Some(targets) = data.get("target").and_then(TomlValue::as_table) {
            if targets
                .values()
                .any(|t| t.as_table().is_some_and(|m| m.contains_key("runner")))
            {
                return Err("Cargo config supplies a target runner".to_string());
            }
        }
    }
    if ["RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTDOC"]
        .iter()
        .any(|k| env::var_os(k).is_some())
        || env::vars()
            .any(|(k, _)| k.starts_with("CARGO_TARGET_") && k.ends_with("_RUNNER"))
    {
        return Err("the toolchain supplies a custom compiler or runner".to_string());
    }
    Ok(())
}

pub(crate) fn contains_launcher_env(bytes: &[u8]) -> bool {
    if crate::record::contains(bytes, b"CLIPPY_ARGS") {
        return true;
    }
    const RUST_SUFFIXES: &[&[u8]] = &[
        b"C_WORKSPACE_WRAPPER",
        b"UP_TOOLCHAIN_SOURCE",
        b"_RECURSION_COUNT",
    ];
    let mut pos = 0;
    while let Some(offset) = bytes[pos..].iter().position(|&b| b == b'R') {
        let start = pos + offset;
        if let Some(after_rust) = bytes[start..].strip_prefix(b"RUST") {
            if RUST_SUFFIXES.iter().any(|s| after_rust.starts_with(s)) {
                return true;
            }
            pos = start + 4;
        } else {
            pos = start + 1;
        }
    }
    false
}

pub fn find_launcher_readers(env_cfg: &PlanEnv) -> Result<(), String> {
    let mut found = Vec::new();
    let mut buf = Vec::new();
    for base in [
        env_cfg.cargo_home.join("registry/src"),
        env_cfg.cargo_home.join("git/checkouts"),
    ] {
        if !base.is_dir() {
            continue;
        }
        let mut stack = vec![base];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_file() && p.extension().and_then(|e| e.to_str()) == Some("rs") {
                    if let Ok(mut f) = File::open(&p) {
                        buf.clear();
                        if f.read_to_end(&mut buf).is_ok() && contains_launcher_env(&buf) {
                            found.push(p.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
    }
    found.sort();
    fs::create_dir_all(&env_cfg.boot).map_err(|e| format!("mkdir boot: {e}"))?;
    let body = if found.is_empty() {
        String::new()
    } else {
        format!("{}\n", found.join("\n"))
    };
    fs::write(env_cfg.boot.join("launcher-readers"), body)
        .map_err(|e| format!("write launcher-readers: {e}"))
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finish_hex())
}

/// Deterministically tar each Cargo.lock-pinned git checkout under
/// `$CARGO_HOME/git/checkouts/<repo>-<hash>/<short_rev>` into `env_cfg.git_archives`,
/// excluding `.git` metadata so identical checkouts produce identical content hashes.
pub fn archive_git_checkouts(env_cfg: &PlanEnv) -> Result<(), String> {
    fs::create_dir_all(&env_cfg.git_archives)
        .map_err(|e| format!("mkdir {}: {e}", env_cfg.git_archives.display()))?;
    fs::create_dir_all(&env_cfg.boot).map_err(|e| format!("mkdir boot: {e}"))?;

    let locked_revs: BTreeSet<String> = registry::locked_sources_with_sysroot(
        &env_cfg.source,
        &env_cfg.cwd,
        &env_cfg.cargo_home,
        env_cfg.sysroot.as_deref(),
    )
    .git_crates
    .into_iter()
    .map(|c| c.rev)
    .collect();
    let mut indexed: BTreeMap<String, String> = BTreeMap::new();
    let checkouts = env_cfg.cargo_home.join("git/checkouts");
    if !locked_revs.is_empty() && checkouts.is_dir() {
        let mut repos: Vec<PathBuf> = fs::read_dir(&checkouts)
            .map_err(|e| format!("read_dir {}: {e}", checkouts.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        repos.sort();
        let mut seq = 0usize;
        for repo in repos {
            let Ok(rd) = fs::read_dir(&repo) else {
                continue;
            };
            let mut revs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            revs.sort();
            for checkout in revs {
                let Some(short_rev) = checkout.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if short_rev.len() < 7
                    || !short_rev
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    || !locked_revs.iter().any(|r| r.starts_with(short_rev))
                {
                    continue;
                }
                let root_str = checkout.to_string_lossy().into_owned();
                let tmp = env_cfg.git_archives.join(format!(".tmp-{seq}.tar"));
                seq += 1;
                if let Err(err) =
                    tar::write_archive_excluding(&tmp, std::slice::from_ref(&root_str), &[".git"])
                {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!("archive git checkout {root_str}: {err}"));
                }
                let digest = match file_sha256(&tmp) {
                    Ok(d) => d,
                    Err(err) => {
                        let _ = fs::remove_file(&tmp);
                        return Err(err);
                    }
                };
                let archive_name = format!("git-{digest}.tar");
                let dest = env_cfg.git_archives.join(&archive_name);
                fs::rename(&tmp, &dest)
                    .map_err(|e| format!("rename {}: {e}", dest.display()))?;
                indexed.insert(root_str, archive_name);
            }
        }
    }

    let mut body = String::new();
    for (path, arc) in &indexed {
        body.push_str(path);
        body.push('\t');
        body.push_str(arc);
        body.push('\n');
    }
    fs::write(env_cfg.boot.join("git-archives"), body)
        .map_err(|e| format!("write git-archives: {e}"))
}

fn load_git_archives(boot: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(boot.join("git-archives")) else {
        return map;
    };
    for line in text.lines() {
        if let Some((path, arc)) = line.split_once('\t') {
            if !path.is_empty() && !arc.is_empty() {
                map.insert(path.to_string(), arc.to_string());
            }
        }
    }
    map
}

pub fn survey(env_cfg: &PlanEnv) -> Result<(), String> {
    if !env_cfg.boot.join("launcher-readers").exists() {
        check_config(env_cfg)?;
        fs::create_dir_all(&env_cfg.boot).map_err(|e| format!("mkdir boot: {e}"))?;
        find_launcher_readers(env_cfg)?;
    }
    Ok(())
}

pub fn begin(records: &Path, env_cfg: &PlanEnv) -> Result<(), String> {
    survey(env_cfg)?;
    for run in script_runs(records)? {
        if run.answered(&env_cfg.answers) && !run.served() {
            if let Some(parent) = Path::new(run.out()?).parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }
    Ok(())
}

fn launcher_readers(boot: &Path) -> Vec<PathBuf> {
    fs::read_to_string(boot.join("launcher-readers"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn effective_command(command: &CommandRecord, strip_launcher: bool, readers: &[PathBuf]) -> (ActionSpec, String) {
    if !strip_launcher
        || command
            .package_dir()
            .is_ok_and(|pkg_dir| readers.iter().any(|r| r.starts_with(&pkg_dir)))
    {
        return (command.spec.clone(), command.raw_text.clone());
    }
    let mut spec = command.spec.clone();
    for key in LAUNCHER {
        spec.env.remove(*key);
    }
    let mut text = spec.to_canonical_json();
    text.push('\n');
    (spec, text)
}

fn locked_archives(env_cfg: &PlanEnv) -> BTreeMap<String, LockedCrate> {
    registry::locked_sources_with_sysroot(
        &env_cfg.source,
        &env_cfg.cwd,
        &env_cfg.cargo_home,
        env_cfg.sysroot.as_deref(),
    )
    .crates
    .into_iter()
    .map(|c| (format!("{}-{}", c.name, c.version), c))
    .collect()
}

fn crate_archive(
    root: &Path,
    locked: &BTreeMap<String, LockedCrate>,
    cargo_home: &Path,
) -> Option<CrateRef> {
    let parent = root.parent()?;
    let grandparent = parent.parent()?;
    if grandparent != cargo_home.join("registry/src") {
        return None;
    }
    if !parent.file_name()?.to_str()?.starts_with("index.crates.io-") {
        return None;
    }
    let info = locked.get(root.file_name()?.to_str()?)?;
    Some(CrateRef {
        checksum: info.checksum.clone(),
        name: info.name.clone(),
        path: root.to_string_lossy().into_owned(),
        version: info.version.clone(),
    })
}

enum ExternalRoot {
    CargoHome(PathBuf),
    /// Standard-library sources under `<sysroot>/lib/rustlib/src` (used by `-Z build-std`)
    /// are already resident inside the toolchain container and require no separate mount.
    Sysroot,
}

fn external_root(
    directory: &Path,
    cargo_home: &Path,
    sysroot: Option<&Path>,
) -> Result<ExternalRoot, String> {
    for base in [
        cargo_home.join("registry/src"),
        cargo_home.join("git/checkouts"),
    ] {
        if let Ok(rel) = directory.strip_prefix(&base) {
            let mut comps = rel.components();
            if let (Some(c1), Some(c2)) = (comps.next(), comps.next()) {
                return Ok(ExternalRoot::CargoHome(
                    base.join(c1.as_os_str()).join(c2.as_os_str()),
                ));
            }
        }
    }
    if let Some(sr) = sysroot {
        if directory.starts_with(sr.join("lib/rustlib/src")) {
            return Ok(ExternalRoot::Sysroot);
        }
    }
    Err(format!(
        "source directory outside the workspace or Cargo home: {}",
        directory.display()
    ))
}

fn archive(records: &Path, inputs: &BTreeSet<PathBuf>) -> Result<String, String> {
    if inputs.is_empty() {
        return Ok(String::new());
    }
    let mut names: Vec<String> = inputs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    names.sort();
    let tag = sha256::hex(names.join("\0").as_bytes());
    let views = records.join("views");
    fs::create_dir_all(&views).map_err(|e| format!("mkdir views: {e}"))?;
    let file = views.join(format!("{tag}.tar"));
    if !file.exists() {
        tar::write_archive(&file, &names)
            .map_err(|e| format!("write tar {}: {e}", file.display()))?;
    }
    Ok(file.to_string_lossy().into_owned())
}

struct CompilerInputs {
    edges: BTreeMap<String, BTreeSet<String>>,
    generated: BTreeSet<PathBuf>,
    prebuilt_reads: BTreeSet<String>,
}

fn compiler_inputs(
    command: &CommandRecord,
    outputs: &BTreeMap<String, &CommandRecord>,
    files: &BTreeMap<String, BTreeSet<String>>,
    prebuilt: &BTreeMap<String, String>,
    target: &Path,
) -> Result<CompilerInputs, String> {
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut generated: BTreeSet<PathBuf> = BTreeSet::new();
    let mut prebuilt_reads: BTreeSet<String> = BTreeSet::new();

    for (role, name) in graph::command_paths(command)? {
        let parent = if role == PathRole::File {
            Path::new(&name)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            name.clone()
        };
        if parent == command.out() {
            continue;
        }
        if outputs.contains_key(&parent) {
            let available = files.get(&parent).cloned().unwrap_or_default();
            let names = select_dependency_files(command, &role, &name, &available);
            if !names.is_subset(&available) {
                return Err(format!("the plan does not own {name}"));
            }
            edges.entry(parent).or_default().extend(names);
            continue;
        }
        let path = PathBuf::from(&name);
        if path.starts_with(target) {
            if let Some(out) = path
                .ancestors()
                .map(|p| p.to_string_lossy().into_owned())
                .find(|s| prebuilt.contains_key(s))
            {
                prebuilt_reads.insert(out);
                continue;
            }
            if !path.exists() && matches!(role, PathRole::File | PathRole::Generated) {
                return Err(format!("missing planned input {}", path.display()));
            }
            if path.is_dir() || path.is_file() {
                generated.insert(path);
            }
        }
    }
    Ok(CompilerInputs {
        edges,
        generated,
        prebuilt_reads,
    })
}

pub(crate) fn select_dependency_files(
    command: &CommandRecord,
    role: &PathRole,
    name: &str,
    available: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if *role == PathRole::File {
        if let Some(base) = Path::new(name).file_name() {
            let base = base.to_string_lossy().into_owned();
            // Split-metadata toolchains emit a metadata stub inside `.rlib` and require
            // the companion `.rmeta` in the same directory whenever `.rlib` is read.
            if available.contains(&base) {
                if let Some(stem) = base.strip_suffix(".rlib") {
                    let meta = format!("{stem}.rmeta");
                    if available.contains(&meta) {
                        names.insert(meta);
                    }
                }
            }
            names.insert(base);
        }
        return names;
    }
    let links = command.links();
    for n in available {
        if n.ends_with(".so") || n.ends_with(".a") {
            names.insert(n.clone());
        } else if links {
            if let Some(stem) = n.strip_suffix(".rlib") {
                names.insert(n.clone());
                let meta = format!("{stem}.rmeta");
                if available.contains(&meta) {
                    names.insert(meta);
                }
            }
        } else if n.ends_with(".rmeta") {
            names.insert(n.clone());
        } else if let Some(stem) = n.strip_suffix(".rlib") {
            if !available.contains(&format!("{stem}.rmeta")) {
                names.insert(n.clone());
            }
        }
    }
    names
}

pub fn crate_root(command: &CommandRecord, source: &Path) -> String {
    if command.external(source) || command.kind() != "rustc" {
        return String::new();
    }
    let Ok(directory) = command.package_dir() else {
        return String::new();
    };
    for arg in command.args() {
        if !arg.ends_with(".rs") {
            continue;
        }
        let root = norm_path(&command.cwd().join(arg));
        if root.is_file() {
            if let Ok(rel) = root.strip_prefix(&directory) {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
    }
    String::new()
}

pub fn package_files(
    command: &CommandRecord,
    known: &mut BTreeMap<PathBuf, Vec<String>>,
    source: &Path,
) -> Vec<String> {
    let root = crate_root(command, source);
    if root.is_empty() {
        return Vec::new();
    }
    let Ok(directory) = command.package_dir() else {
        return Vec::new();
    };
    let patterns = known
        .entry(directory.clone())
        .or_insert_with(|| package_files::listed(&directory.join("Cargo.toml")));
    if package_files::keeps(patterns, &root) {
        patterns.clone()
    } else {
        Vec::new()
    }
}

struct DescribedPlan {
    units: BTreeMap<String, Unit>,
    crates: BTreeMap<String, CrateRef>,
    mounted: BTreeSet<String>,
}

fn collect_custom_build_outs(artifacts: &[&Value]) -> BTreeSet<String> {
    let mut scripts = BTreeSet::new();
    for m in artifacts {
        let is_custom = m
            .get("target")
            .and_then(|t| t.get("kind"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("custom-build")));
        if !is_custom {
            continue;
        }
        if let Some(fns) = m.get("filenames").and_then(Value::as_array) {
            for p in fns {
                if let Some(parent) = p.as_str().and_then(|s| Path::new(s).parent()) {
                    scripts.insert(parent.to_string_lossy().into_owned());
                }
            }
        }
    }
    scripts
}

fn scan_output_files(
    outputs: &BTreeMap<String, &CommandRecord>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut files = BTreeMap::new();
    for out in outputs.keys() {
        let p = Path::new(out);
        if !p.is_dir() {
            continue;
        }
        let mut set = BTreeSet::new();
        if let Ok(rd) = fs::read_dir(p) {
            for entry in rd.flatten() {
                if entry.path().is_file() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if !fname.ends_with(".d") {
                        set.insert(fname);
                    }
                }
            }
        }
        files.insert(out.clone(), set);
    }
    files
}

fn collect_test_executables(artifacts: &[&Value]) -> BTreeMap<String, PathBuf> {
    let mut tests = BTreeMap::new();
    for m in artifacts {
        let Some(exe) = m.get("executable").and_then(Value::as_str) else {
            continue;
        };
        if exe.is_empty() {
            continue;
        }
        let is_test_prof = m
            .get("profile")
            .and_then(|p| p.get("test"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_test_kind = m
            .get("target")
            .and_then(|t| t.get("kind"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("test")));
        if is_test_prof || is_test_kind {
            if let Some(parent) = Path::new(exe).parent() {
                tests.insert(parent.to_string_lossy().into_owned(), PathBuf::from(exe));
            }
        }
    }
    tests
}

fn collect_runners(commands: &[CommandRecord]) -> BTreeMap<String, &CommandRecord> {
    let mut runners = BTreeMap::new();
    for c in commands {
        if c.kind() == "run" {
            let resolved = fs::canonicalize(c.program())
                .unwrap_or_else(|_| norm_path(Path::new(c.program())));
            runners.insert(resolved.to_string_lossy().into_owned(), c);
        }
    }
    runners
}

pub(crate) fn collect_published_finals(
    cmd: &CommandRecord,
    out: &str,
    out_files: &BTreeSet<String>,
    bins: &mut BTreeMap<String, (String, String)>,
) -> Vec<ArtifactFile> {
    let stamp = Path::new(out)
        .parent()
        .and_then(Path::file_name)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dash_stamp = format!("-{stamp}");
    let any_stamped = out_files.iter().any(|f| f.contains(&dash_stamp));
    let top = PathBuf::from(out.split("/build/").next().unwrap_or(out));
    let mut finals = Vec::new();
    for file in out_files {
        if file.ends_with(".rmeta") || (!file.contains(&dash_stamp) && any_stamped) {
            continue;
        }
        let mut filename = file.replacen(&dash_stamp, "", 1);
        // Cargo restores hyphens in the binary name but keeps rustc's target suffix.
        if let (Some(bin), Some(name)) = (
            cmd.spec.env.get("CARGO_BIN_NAME"),
            cmd.values("--crate-name").first(),
        ) {
            if let Some(suffix) = filename.strip_prefix(name) {
                filename = format!("{bin}{suffix}");
            }
        }
        let published = top.join(filename);
        if published.is_file() {
            let pub_str = published.to_string_lossy().into_owned();
            finals.push(ArtifactFile {
                name: file.clone(),
                path: pub_str.clone(),
            });
            bins.insert(pub_str, (out.to_string(), file.clone()));
        }
    }
    finals
}

fn build_base_unit(
    cmd: &CommandRecord,
    tests: &BTreeMap<String, PathBuf>,
    files: &BTreeMap<String, BTreeSet<String>>,
    readers: &[PathBuf],
    manifests: &mut BTreeMap<PathBuf, Vec<String>>,
    bins: &mut BTreeMap<String, (String, String)>,
    env_cfg: &PlanEnv,
) -> Result<(String, Unit), String> {
    let external = cmd.external(&env_cfg.source);
    let out = cmd.out();
    let package = cmd
        .spec
        .env
        .get("CARGO_PKG_NAME")
        .cloned()
        .ok_or_else(|| format!("missing CARGO_PKG_NAME in {}", cmd.script.display()))?;
    let name = cmd
        .values("--crate-name")
        .first()
        .cloned()
        .ok_or_else(|| format!("missing --crate-name in {}", cmd.script.display()))?;
    let kind = if cmd.kind() == "rustdoc" {
        UnitKind::Doctest
    } else if tests.contains_key(out) {
        UnitKind::Test
    } else {
        UnitKind::Lib
    };
    let finals = if kind == UnitKind::Lib && !external {
        files
            .get(out)
            .map(|out_files| collect_published_finals(cmd, out, out_files, bins))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let prog_name = Path::new(cmd.program())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let clippy = prog_name == "clippy-driver";
    let strip_launcher = external && cmd.kind() == "rustc" && !clippy;
    let (eff_spec, command_text) = effective_command(cmd, strip_launcher, readers);
    let dir = cmd.package_dir()?.to_string_lossy().into_owned();
    let cmd_hash = command_hash(&dir, out, &eff_spec);
    let opt_level = extract_opt_level(&eff_spec.argv);
    let lto = extract_lto(&eff_spec.argv);

    let unit = Unit {
        clippy,
        command: command_text,
        command_hash: cmd_hash,
        deps: Vec::new(),
        detached: false,
        dir,
        executable: String::new(),
        external,
        files: package_files(cmd, manifests, &env_cfg.source),
        finals,
        helpers: Vec::new(),
        inputs: Vec::new(),
        kind,
        lto,
        name,
        opt_level,
        out: out.to_string(),
        package,
        prebuilt: Vec::new(),
        recorded: sha256::hex(cmd.raw_text.as_bytes()),
        root: crate_root(cmd, &env_cfg.source),
        runner: String::new(),
        runtime: Vec::new(),
        runtime_prebuilt: Vec::new(),
        runtime_tmp: String::new(),
        runtime_view: String::new(),
        script: cmd.script.to_string_lossy().into_owned(),
        sources: Vec::new(),
        view: String::new(),
    };
    Ok((cmd.unit_key(), unit))
}

struct TestRuntime {
    runner: String,
    executable: String,
    runtime: Vec<ArtifactInput>,
    runtime_view: String,
    runtime_prebuilt: Vec<String>,
    runtime_tmp: String,
}

struct PinnedSources<'a> {
    prebuilt: &'a BTreeMap<String, String>,
    git_archives: &'a BTreeMap<String, String>,
    locked: &'a BTreeMap<String, LockedCrate>,
}

struct DescribeCtx<'a> {
    records: &'a Path,
    outputs: BTreeMap<String, &'a CommandRecord>,
    files: BTreeMap<String, BTreeSet<String>>,
    tests: BTreeMap<String, PathBuf>,
    runners: BTreeMap<String, &'a CommandRecord>,
    pinned: &'a PinnedSources<'a>,
    env_cfg: &'a PlanEnv,
    crates: BTreeMap<String, CrateRef>,
    mounted: BTreeSet<String>,
}

impl<'a> DescribeCtx<'a> {
    fn resolve_test_runtime(
        &mut self,
        cmd: &CommandRecord,
        is_external: bool,
        edges: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<TestRuntime, String> {
        let executable = self
            .tests
            .get(cmd.out())
            .ok_or_else(|| format!("missing test executable for {}", cmd.out()))?;
        let resolved_exe = fs::canonicalize(executable)
            .unwrap_or_else(|_| norm_path(executable))
            .to_string_lossy()
            .into_owned();
        let runner = self
            .runners
            .remove(&resolved_exe)
            .ok_or_else(|| format!("Cargo did not report running {}", executable.display()))?;

        // Rewrite `harness = false` test runners (compiled without `--test`) so
        // `/w/unit run` invokes them directly instead of probing `libtest --list`.
        if !cmd.args().iter().any(|a| a == "--test") && runner.spec.kind == "run" {
            let mut custom = runner.spec.clone();
            custom.kind = "run-custom".to_string();
            let body = format!("{}\n", custom.to_canonical_json());
            fs::write(&runner.script, body.as_bytes()).map_err(|e| {
                format!("write custom runner spec {}: {e}", runner.script.display())
            })?;
        }

        let tmp = cmd
            .spec
            .env
            .get("CARGO_TARGET_TMPDIR")
            .cloned()
            .unwrap_or_default();
        if !tmp.is_empty() && !norm_path(Path::new(&tmp)).starts_with(&self.env_cfg.target) {
            return Err(
                "Cargo supplied a test temporary directory outside the target tree".to_string(),
            );
        }

        let mut runtime_paths = BTreeSet::new();
        let mut loaded = BTreeSet::new();
        if let Some(out_dir) = cmd.spec.env.get("OUT_DIR") {
            if !out_dir.is_empty() {
                if self.pinned.prebuilt.contains_key(out_dir) {
                    loaded.insert(out_dir.clone());
                } else {
                    runtime_paths.insert(PathBuf::from(out_dir));
                }
            }
        }
        if is_external {
            if let ExternalRoot::CargoHome(root) = external_root(
                &cmd.package_dir()?,
                &self.env_cfg.cargo_home,
                self.env_cfg.sysroot.as_deref(),
            )? {
                let root_str = root.to_string_lossy().into_owned();
                if self.pinned.git_archives.contains_key(&root_str) {
                    loaded.insert(root_str);
                } else {
                    runtime_paths.insert(root);
                }
            }
        }

        let mut runtime_dyn = Vec::new();
        if let Some(ld) = runner.spec.env.get("LD_LIBRARY_PATH") {
            for search in ld.split(':').filter(|s| !s.is_empty()) {
                let path = Path::new(search);
                if edges.contains_key(search) {
                    if let Some(fset) = self.files.get(search) {
                        for f in fset {
                            if f.contains(".so") {
                                runtime_dyn.push(ArtifactInput::new(search, f, None));
                            }
                        }
                    }
                } else if let Some(pre) = path
                    .ancestors()
                    .map(|p| p.to_string_lossy().into_owned())
                    .find(|s| self.pinned.prebuilt.contains_key(s))
                {
                    loaded.insert(pre);
                } else if path.starts_with(&self.env_cfg.target) && path.is_dir() {
                    if let Ok(rd) = fs::read_dir(path) {
                        for entry in rd.flatten() {
                            if entry.file_name().to_string_lossy().contains(".so") {
                                runtime_paths.insert(entry.path());
                            }
                        }
                    }
                }
            }
        }

        self.mounted.extend(loaded.iter().cloned());
        Ok(TestRuntime {
            runner: runner.script.to_string_lossy().into_owned(),
            executable: executable
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            runtime: runtime_dyn,
            runtime_view: archive(self.records, &runtime_paths)?,
            runtime_prebuilt: loaded.into_iter().collect(),
            runtime_tmp: tmp,
        })
    }
}

fn collect_artifact_paths(artifacts: &[&Value]) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for m in artifacts {
        if let Some(exe) = m.get("executable").and_then(Value::as_str) {
            if !exe.is_empty() {
                paths.insert(norm_path(Path::new(exe)).to_string_lossy().into_owned());
            }
        }
        if let Some(fns) = m.get("filenames").and_then(Value::as_array) {
            for f in fns {
                if let Some(s) = f.as_str() {
                    if !s.is_empty() {
                        paths.insert(norm_path(Path::new(s)).to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    paths
}

fn resolve_helper_binaries(
    cmd: &CommandRecord,
    unit_key: &str,
    bins: &BTreeMap<String, (String, String)>,
    artifact_paths: &BTreeSet<String>,
    target: &Path,
) -> Result<(Vec<ArtifactInput>, BTreeSet<String>), String> {
    let mut helpers = Vec::new();
    let mut helper_outs = BTreeSet::new();
    let target_norm = norm_path(target);
    for (ename, epath) in &cmd.spec.env {
        if !ename.starts_with("CARGO_BIN_EXE_") {
            continue;
        }
        let normalized = norm_path(Path::new(epath));
        let norm_str = normalized.to_string_lossy();
        if let Some((hout, hfile)) = bins.get(epath).or_else(|| bins.get(norm_str.as_ref())) {
            if hout != unit_key {
                helper_outs.insert(hout.clone());
                helpers.push(ArtifactInput::new(hout, hfile, Some(epath)));
            }
            continue;
        }
        // Cargo exports `CARGO_BIN_EXE_*` to integration tests for every `[[bin]]`
        // in the package, including targets skipped for unmet `required-features`.
        // Skip only paths under `target` that Cargo neither reported as an artifact
        // nor created on disk; any built or external binary fails closed.
        let unbuilt = normalized.starts_with(&target_norm)
            && !artifact_paths.contains(norm_str.as_ref())
            && matches!(
                fs::symlink_metadata(&normalized),
                Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
            );
        if !unbuilt {
            return Err(format!("unowned Cargo binary {epath}"));
        }
    }
    Ok((helpers, helper_outs))
}

fn describe(
    records: &Path,
    commands: &[CommandRecord],
    messages: &[Value],
    pinned: &PinnedSources<'_>,
    selected: Option<&BTreeSet<String>>,
    env_cfg: &PlanEnv,
) -> Result<DescribedPlan, String> {
    let outputs = graph::command_outputs(commands, &env_cfg.target)?;
    let artifacts: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("reason").and_then(Value::as_str) == Some("compiler-artifact"))
        .collect();
    let scripts = collect_custom_build_outs(&artifacts);
    let chosen: Vec<&CommandRecord> = commands
        .iter()
        .filter(|cmd| {
            cmd.kind() != "run"
                && match selected {
                    None => !scripts.contains(cmd.out()),
                    Some(sel) => sel.contains(cmd.out()),
                }
        })
        .collect();

    let files = scan_output_files(&outputs);
    let tests = if selected.is_none() {
        collect_test_executables(&artifacts)
    } else {
        BTreeMap::new()
    };
    let mut ctx = DescribeCtx {
        records,
        outputs,
        files,
        tests,
        runners: collect_runners(commands),
        pinned,
        env_cfg,
        crates: BTreeMap::new(),
        mounted: BTreeSet::new(),
    };
    let readers = launcher_readers(&env_cfg.boot);

    let mut bins = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    let mut units = BTreeMap::new();
    for cmd in &chosen {
        let (key, unit) = build_base_unit(
            cmd,
            &ctx.tests,
            &ctx.files,
            &readers,
            &mut manifests,
            &mut bins,
            ctx.env_cfg,
        )?;
        units.insert(key, unit);
    }

    let artifact_paths = collect_artifact_paths(&artifacts);
    let unit_keys: BTreeSet<String> = units.keys().cloned().collect();
    for cmd in &chosen {
        let key = cmd.unit_key();
        let CompilerInputs {
            edges,
            mut generated,
            mut prebuilt_reads,
        } = compiler_inputs(
            cmd,
            &ctx.outputs,
            &ctx.files,
            ctx.pinned.prebuilt,
            &ctx.env_cfg.target,
        )?;
        if let Some(missing) = edges.keys().find(|k| !unit_keys.contains(*k)) {
            return Err(format!(
                "{} reads {missing}, which the plan does not build",
                units[&key].name
            ));
        }

        let is_external = units[&key].external;
        let unit_kind = units[&key].kind;
        let mut sources = Vec::new();
        if is_external {
            if let ExternalRoot::CargoHome(root) = external_root(
                &cmd.package_dir()?,
                &ctx.env_cfg.cargo_home,
                ctx.env_cfg.sysroot.as_deref(),
            )? {
                let root_str = root.to_string_lossy().into_owned();
                let archived = (cmd.kind() == "rustc")
                    .then(|| crate_archive(&root, ctx.pinned.locked, &ctx.env_cfg.cargo_home))
                    .flatten();
                if let Some(arc) = archived {
                    ctx.crates.insert(root_str.clone(), arc);
                    sources.push(root_str);
                } else if cmd.kind() == "rustc" && ctx.pinned.git_archives.contains_key(&root_str) {
                    prebuilt_reads.insert(root_str);
                } else {
                    generated.insert(root);
                }
            }
        }
        ctx.mounted.extend(prebuilt_reads.iter().cloned());

        let (helpers, helper_outs) =
            resolve_helper_binaries(cmd, &key, &bins, &artifact_paths, &ctx.env_cfg.target)?;
        let mut deps: BTreeSet<String> = edges.keys().cloned().collect();
        deps.extend(helper_outs);

        let mut inputs_arr = Vec::new();
        for (p, names) in &edges {
            for f in names {
                inputs_arr.push(ArtifactInput::new(p, f, None));
            }
        }
        let view = archive(ctx.records, &generated)?;

        let test_rt = if unit_kind == UnitKind::Test {
            Some(ctx.resolve_test_runtime(cmd, is_external, &edges)?)
        } else {
            None
        };

        let Some(u) = units.get_mut(&key) else {
            return Err(format!("missing unit {key}"));
        };
        u.deps = deps.into_iter().collect();
        u.helpers = helpers;
        u.inputs = inputs_arr;
        u.prebuilt = prebuilt_reads.into_iter().collect();
        u.sources = sources;
        u.view = view;
        if let Some(rt) = test_rt {
            u.executable = rt.executable;
            u.runner = rt.runner;
            u.runtime = rt.runtime;
            u.runtime_prebuilt = rt.runtime_prebuilt;
            u.runtime_tmp = rt.runtime_tmp;
            u.runtime_view = rt.runtime_view;
        }
    }

    if selected.is_none() && !ctx.runners.is_empty() {
        return Err("Cargo ran targets that were absent from the recorded plan".to_string());
    }
    Ok(DescribedPlan {
        units,
        crates: ctx.crates,
        mounted: ctx.mounted,
    })
}

fn script_reads(
    records: &Path,
    run: &ScriptRun,
    outputs: &BTreeMap<String, &CommandRecord>,
    pinned: &PinnedSources<'_>,
    crates: &mut BTreeMap<String, CrateRef>,
    env_cfg: &PlanEnv,
) -> Result<(Vec<String>, Vec<String>, String), String> {
    let mut roots = BTreeSet::new();
    let mut record_external_root = |dir: &Path| -> Result<(), String> {
        if let ExternalRoot::CargoHome(root) =
            external_root(dir, &env_cfg.cargo_home, env_cfg.sysroot.as_deref())?
        {
            roots.insert(root);
        }
        Ok(())
    };
    if run.command.external(&env_cfg.source) {
        record_external_root(&run.command.package_dir()?)?;
    }
    let mut reads = BTreeSet::new();
    let run_out = run.out()?;
    for cmd in outputs.values() {
        if cmd.spec.env.get("OUT_DIR").map(String::as_str) != Some(run_out) {
            continue;
        }
        for dep in graph::ancestors(cmd, outputs)? {
            if let Some(dep_cmd) = outputs.get(&dep) {
                if let Some(fed) = dep_cmd.spec.env.get("OUT_DIR") {
                    if !fed.is_empty() && fed != run_out {
                        reads.insert(fed.clone());
                        if dep_cmd.external(&env_cfg.source) {
                            record_external_root(&dep_cmd.package_dir()?)?;
                        }
                    }
                }
            }
        }
    }
    // External `[build-dependencies]` compiled into `build_script_*` may embed
    // `env!("CARGO_MANIFEST_DIR")` (or read their own `OUT_DIR`) at script runtime,
    // such as `*-src` crates bundling C sources without a `build.rs` of their own.
    let compiled = run.compiled();
    for dep in graph::closure([compiled.clone()], outputs)? {
        if dep == compiled {
            continue;
        }
        if let Some(dep_cmd) = outputs.get(&dep) {
            if dep_cmd.external(&env_cfg.source) {
                record_external_root(&dep_cmd.package_dir()?)?;
            }
            if let Some(fed) = dep_cmd.spec.env.get("OUT_DIR") {
                if !fed.is_empty() && fed != run_out && pinned.prebuilt.contains_key(fed) {
                    reads.insert(fed.clone());
                }
            }
        }
    }
    for (k, v) in &run.command.spec.env {
        if k.starts_with("DEP_") {
            let p = Path::new(v);
            if p.starts_with(&env_cfg.target) {
                if let Some(out) = p
                    .ancestors()
                    .map(|a| a.to_string_lossy().into_owned())
                    .find(|s| pinned.prebuilt.contains_key(s))
                {
                    reads.insert(out);
                }
            }
        }
    }
    let mut sources = Vec::new();
    let mut unpinned = BTreeSet::new();
    for root in roots {
        let root_str = root.to_string_lossy().into_owned();
        if let Some(arc) = crate_archive(&root, pinned.locked, &env_cfg.cargo_home) {
            crates.insert(root_str.clone(), arc);
            sources.push(root_str);
        } else if pinned.git_archives.contains_key(&root_str) {
            reads.insert(root_str);
        } else {
            unpinned.insert(root);
        }
    }
    let view = archive(records, &unpinned)?;
    Ok((sources, reads.into_iter().collect(), view))
}

fn collect_prebuilt_outputs(
    mounted: BTreeSet<String>,
    prebuilt: &BTreeMap<String, String>,
) -> Vec<PrebuiltOutput> {
    mounted
        .into_iter()
        .filter_map(|path| {
            prebuilt.get(&path).map(|arc| PrebuiltOutput {
                archive: arc.clone(),
                path,
            })
        })
        .collect()
}

pub fn final_plan(
    records: &Path,
    commands: &[CommandRecord],
    messages: &[Value],
    env_cfg: &PlanEnv,
) -> Result<(), String> {
    let runs = script_runs(records)?;
    for run in &runs {
        if !run.answered(&env_cfg.answers) {
            let pkg = run
                .command
                .spec
                .env
                .get("CARGO_PKG_NAME")
                .map_or("?", String::as_str);
            return Err(format!("the build script of {pkg} did not run"));
        }
    }

    let mut prebuilt = BTreeMap::new();
    for run in &runs {
        prebuilt.insert(run.out()?.to_string(), format!("{}.tar", run.key));
    }
    let git_archives = load_git_archives(&env_cfg.boot);
    let mut all_prebuilt = prebuilt.clone();
    all_prebuilt.extend(git_archives.iter().map(|(k, v)| (k.clone(), v.clone())));

    let locked = locked_archives(env_cfg);
    let pinned = PinnedSources {
        prebuilt: &prebuilt,
        git_archives: &git_archives,
        locked: &locked,
    };
    let DescribedPlan {
        units,
        crates,
        mounted,
    } = describe(records, commands, messages, &pinned, None, env_cfg)?;
    let mut ordered = graph::order_units(units)?;
    let detached = graph::detach_units(&mut ordered, &crates, &all_prebuilt)?;
    fs::write(records.join("detached.json"), detached.to_json_string())
        .map_err(|e| format!("write detached.json: {e}"))?;

    let plan = Plan {
        crates: crates.into_values().collect(),
        prebuilt: collect_prebuilt_outputs(mounted, &all_prebuilt),
        supported: true,
        units: ordered,
    };
    fs::write(records.join("plan.json"), plan.to_json_string())
        .map_err(|e| format!("write plan.json: {e}"))
}

pub fn wave(
    records: &Path,
    commands: &[CommandRecord],
    messages: &[Value],
    external_only: bool,
    env_cfg: &PlanEnv,
) -> Result<(), String> {
    let outputs = graph::command_outputs(commands, &env_cfg.target)?;
    let runs = script_runs(records)?;

    let Some(WaveSelection {
        waiting,
        ready,
        selected,
        more,
        pending_closure,
    }) = graph::select_wave(&outputs, &runs, external_only, env_cfg)?
    else {
        final_plan(records, commands, messages, env_cfg)?;
        fs::write(records.join("wave.json"), WavePlan::empty(true).to_json_string())
            .map_err(|e| format!("write wave.json: {e}"))?;
        return Ok(());
    };

    let mut prebuilt = BTreeMap::new();
    for run in &runs {
        let ro = run.out()?;
        if !waiting.contains_key(ro) {
            prebuilt.insert(ro.to_string(), format!("{}.tar", run.key));
        }
    }
    let git_archives = load_git_archives(&env_cfg.boot);
    let mut all_prebuilt = prebuilt.clone();
    all_prebuilt.extend(git_archives.iter().map(|(k, v)| (k.clone(), v.clone())));

    let locked = locked_archives(env_cfg);
    let pinned = PinnedSources {
        prebuilt: &prebuilt,
        git_archives: &git_archives,
        locked: &locked,
    };
    let DescribedPlan {
        units,
        mut crates,
        mut mounted,
    } = describe(
        records,
        commands,
        messages,
        &pinned,
        Some(&selected),
        env_cfg,
    )?;
    let ordered = graph::order_units(units)?;

    let mut reads = Vec::new();
    if more && !selected.is_empty() {
        let files = scan_output_files(&outputs);
        let mut reads_set = BTreeSet::new();
        for out in &pending_closure {
            if selected.contains(out) {
                continue;
            }
            if let Some(cmd) = outputs.get(out) {
                let ci = compiler_inputs(cmd, &outputs, &files, &prebuilt, &env_cfg.target)?;
                for (dep, names) in ci.edges {
                    if selected.contains(&dep) {
                        for name in names {
                            reads_set.insert((dep.clone(), name));
                        }
                    }
                }
            }
        }
        reads = reads_set
            .into_iter()
            .map(|(output, name)| DetachedRead { name, output })
            .collect();
    }

    let mut scripts = Vec::with_capacity(ready.len());
    for run in &ready {
        let (sources, script_pre, view) =
            script_reads(records, run, &outputs, &pinned, &mut crates, env_cfg)?;
        mounted.extend(script_pre.iter().cloned());
        let prog_name = Path::new(run.command.program())
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let compiled_cmd = outputs[&run.compiled()];
        let package = run
            .command
            .spec
            .env
            .get("CARGO_PKG_NAME")
            .or_else(|| compiled_cmd.spec.env.get("CARGO_PKG_NAME"))
            .cloned()
            .unwrap_or_default();
        scripts.push(ScriptJob {
            command: run.command.raw_text.clone(),
            dir: run.command.package_dir()?.to_string_lossy().into_owned(),
            external: run.command.external(&env_cfg.source),
            key: run.key.clone(),
            name: run.name(),
            out: run.out()?.to_string(),
            package,
            prebuilt: script_pre,
            program: ArtifactInput::new(&run.compiled(), &prog_name, Some(run.command.program())),
            root: crate_root(compiled_cmd, &env_cfg.source),
            sources,
            view,
        });
    }

    let wave_plan = WavePlan {
        crates: crates.into_values().collect(),
        more,
        prebuilt: collect_prebuilt_outputs(mounted, &all_prebuilt),
        reads,
        scripts,
        supported: true,
        units: ordered,
    };
    fs::write(records.join("wave.json"), wave_plan.to_json_string())
        .map_err(|e| format!("write wave.json: {e}"))
}

pub fn run_wave(records: &Path, external_only: bool, env_cfg: &PlanEnv) -> Result<(), String> {
    let commands = load_commands(records)?;
    let messages = load_messages(records)?;
    wave(records, &commands, &messages, external_only, env_cfg)
}
