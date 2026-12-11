//! Turn Cargo's recorded JSON invocations into typed action plans (`plan.json`, `wave.json`, `detached.json`).

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::graph::{self, PathRole, WaveSelection};
use crate::json::{self, ActionSpec, Value};
use crate::package_files::{self, dedup_preserve_order, norm_path};
use crate::plan_inputs::{self, CompiledUnit, Paths};
use crate::registry::{self, LockedCrate};
use crate::schema::{
    ArtifactFile, ArtifactInput, CrateRef, Plan, PrebuiltOutput, ScriptJob, ServedUnit, Unit,
    UnitKind, WavePlan,
};
use crate::sha256::{self, Sha256};
use crate::tar;
use crate::toml::{self, TomlValue};

pub const DEFAULT_TARGET: &str = "/t";
pub const DEFAULT_SOURCE: &str = "/src";
pub const DEFAULT_BOOTSTRAP: &str = "/boot";
pub const DEFAULT_ANSWERS: &str = "/answers";
pub const DEFAULT_BUILT: &str = "/built";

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
    pub view: PathBuf,
    pub cargo_home: PathBuf,
    pub boot: PathBuf,
    pub answers: PathBuf,
    pub built: PathBuf,
}

impl Default for PlanEnv {
    fn default() -> Self {
        PlanEnv {
            target: PathBuf::from(DEFAULT_TARGET),
            source: PathBuf::from(DEFAULT_SOURCE),
            view: PathBuf::from(plan_inputs::DEFAULT_VIEW),
            cargo_home: PathBuf::from(
                env::var("CARGO_HOME").unwrap_or_else(|_| "/usr/local/cargo".to_string()),
            ),
            boot: PathBuf::from(DEFAULT_BOOTSTRAP),
            answers: PathBuf::from(DEFAULT_ANSWERS),
            built: PathBuf::from(DEFAULT_BUILT),
        }
    }
}

impl PlanEnv {
    pub fn paths(&self) -> Paths<'_> {
        Paths {
            source: &self.source,
            view: &self.view,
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

    pub fn compiled_from(&self) -> Option<Vec<PathBuf>> {
        let name = self.values("--crate-name").first().map_or("", String::as_str);
        let extra = self
            .values("-C")
            .iter()
            .find_map(|v| v.strip_prefix("extra-filename="))
            .unwrap_or("");
        let depfile = Path::new(self.out()).join(format!("{name}{extra}.d"));
        if !depfile.is_file() {
            return None;
        }
        let inputs = plan_inputs::dep_inputs(&depfile)?;
        Some(
            inputs
                .into_iter()
                .map(|p| {
                    let joined = self.cwd().join(p);
                    fs::canonicalize(&joined).unwrap_or_else(|_| norm_path(&joined))
                })
                .collect(),
        )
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
    for directory in [
        env_cfg.source.join(".cargo"),
        env_cfg.cargo_home.clone(),
        PathBuf::from("/.cargo"),
    ] {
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

pub fn find_launcher_readers(env_cfg: &PlanEnv) -> Result<(), String> {
    let mut found = Vec::new();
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
                    if let Ok(bytes) = fs::read(&p) {
                        if LAUNCHER
                            .iter()
                            .any(|needle| crate::record::contains(&bytes, needle.as_bytes()))
                        {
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
    let sums = env_cfg.built.join("sums");
    if let Ok(text) = fs::read_to_string(&sums) {
        for given in text.lines() {
            let Some(stem) = given.split_whitespace().next() else {
                continue;
            };
            let spec_path = records.join(format!("{stem}.json"));
            let served_path = records.join(format!("{stem}.json.served"));
            if !served_path.exists() {
                let cmd = CommandRecord::read(&spec_path)?;
                if let Some(parent) = Path::new(cmd.out()).parent() {
                    let _ = fs::remove_dir_all(parent);
                }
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
    registry::locked_crates_in(&env_cfg.source, &env_cfg.cargo_home)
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

fn registry_root(directory: &Path, cargo_home: &Path) -> Result<PathBuf, String> {
    for base in [
        cargo_home.join("registry/src"),
        cargo_home.join("git/checkouts"),
    ] {
        if let Ok(rel) = directory.strip_prefix(&base) {
            let mut comps = rel.components();
            if let (Some(c1), Some(c2)) = (comps.next(), comps.next()) {
                return Ok(base.join(c1.as_os_str()).join(c2.as_os_str()));
            }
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

fn select_dependency_files(
    command: &CommandRecord,
    role: &PathRole,
    name: &str,
    available: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if *role == PathRole::File {
        if let Some(base) = Path::new(name).file_name() {
            names.insert(base.to_string_lossy().into_owned());
        }
        return names;
    }
    let primary_suffix = if command.links() { ".rlib" } else { ".rmeta" };
    for n in available {
        if n.ends_with(".so") || n.ends_with(".a") || n.ends_with(primary_suffix) {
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

fn collect_published_finals(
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
        let mut published = top.join(file.replacen(&dash_stamp, "", 1));
        if !file.contains('.') && !published.is_file() {
            let bin_name = cmd
                .spec
                .env
                .get("CARGO_BIN_NAME")
                .map_or(file.as_str(), String::as_str);
            published = top.join(bin_name);
        }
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

struct DescribeCtx<'a> {
    records: &'a Path,
    outputs: BTreeMap<String, &'a CommandRecord>,
    files: BTreeMap<String, BTreeSet<String>>,
    tests: BTreeMap<String, PathBuf>,
    runners: BTreeMap<String, &'a CommandRecord>,
    prebuilt: &'a BTreeMap<String, String>,
    locked: &'a BTreeMap<String, LockedCrate>,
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
                if self.prebuilt.contains_key(out_dir) {
                    loaded.insert(out_dir.clone());
                } else {
                    runtime_paths.insert(PathBuf::from(out_dir));
                }
            }
        }
        if is_external {
            runtime_paths.insert(registry_root(
                &cmd.package_dir()?,
                &self.env_cfg.cargo_home,
            )?);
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
                    .find(|s| self.prebuilt.contains_key(s))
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

fn resolve_helper_binaries(
    cmd: &CommandRecord,
    unit_key: &str,
    bins: &BTreeMap<String, (String, String)>,
) -> Result<(Vec<ArtifactInput>, BTreeSet<String>), String> {
    let mut helpers = Vec::new();
    let mut helper_outs = BTreeSet::new();
    for (ename, epath) in &cmd.spec.env {
        if !ename.starts_with("CARGO_BIN_EXE_") {
            continue;
        }
        let Some((hout, hfile)) = bins.get(epath) else {
            return Err(format!("unowned Cargo binary {epath}"));
        };
        if hout != unit_key {
            helper_outs.insert(hout.clone());
            helpers.push(ArtifactInput::new(hout, hfile, Some(epath)));
        }
    }
    Ok((helpers, helper_outs))
}

fn describe(
    records: &Path,
    commands: &[CommandRecord],
    messages: &[Value],
    prebuilt: &BTreeMap<String, String>,
    locked: &BTreeMap<String, LockedCrate>,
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
        prebuilt,
        locked,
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

    let unit_keys: BTreeSet<String> = units.keys().cloned().collect();
    for cmd in &chosen {
        let key = cmd.unit_key();
        let CompilerInputs {
            edges,
            mut generated,
            prebuilt_reads,
        } = compiler_inputs(
            cmd,
            &ctx.outputs,
            &ctx.files,
            ctx.prebuilt,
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
            let root = registry_root(&cmd.package_dir()?, &ctx.env_cfg.cargo_home)?;
            let archived = (cmd.kind() == "rustc")
                .then(|| crate_archive(&root, ctx.locked, &ctx.env_cfg.cargo_home))
                .flatten();
            if let Some(arc) = archived {
                let root_str = root.to_string_lossy().into_owned();
                ctx.crates.insert(root_str.clone(), arc);
                sources.push(root_str);
            } else {
                generated.insert(root);
            }
        }
        ctx.mounted.extend(prebuilt_reads.iter().cloned());

        let (helpers, helper_outs) = resolve_helper_binaries(cmd, &key, &bins)?;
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

fn note_required(
    required: &BTreeSet<String>,
    outputs: &BTreeMap<String, &CommandRecord>,
    runs: &[ScriptRun],
    env_cfg: &PlanEnv,
) -> Result<(), String> {
    fs::create_dir_all(&env_cfg.boot).map_err(|e| format!("mkdir boot: {e}"))?;
    let req_body: String = required.iter().map(|out| format!("{out}\n")).collect();
    fs::write(env_cfg.boot.join("required"), req_body)
        .map_err(|e| format!("write required: {e}"))?;

    let mut run_outs: Vec<String> = Vec::with_capacity(runs.len());
    for r in runs {
        run_outs.push(r.out()?.to_string());
    }
    run_outs.sort();
    let runs_body: String = run_outs.iter().map(|out| format!("{out}\n")).collect();
    fs::write(env_cfg.boot.join("script-runs"), runs_body)
        .map_err(|e| format!("write script-runs: {e}"))?;

    let scripts: BTreeSet<String> = runs.iter().map(ScriptRun::compiled).collect();
    if scripts
        .intersection(required)
        .any(|out| outputs.get(out).is_some_and(|c| !c.external(&env_cfg.source)))
    {
        fs::write(env_cfg.boot.join("workspace-scripts"), b"")
            .map_err(|e| format!("write workspace-scripts: {e}"))?;
    }

    let mut linked = BTreeSet::new();
    for out in required {
        if !scripts.contains(out) {
            if let Some(cmd) = outputs.get(out) {
                if !cmd.external(&env_cfg.source) {
                    linked.insert(cmd.package_dir()?.to_string_lossy().into_owned());
                }
            }
        }
    }
    if !linked.is_empty() {
        let body: String = linked.iter().map(|p| format!("{p}\n")).collect();
        fs::write(env_cfg.boot.join("needs-source"), body)
            .map_err(|e| format!("write needs-source: {e}"))?;
    }
    Ok(())
}

fn script_reads(
    records: &Path,
    run: &ScriptRun,
    outputs: &BTreeMap<String, &CommandRecord>,
    locked: &BTreeMap<String, LockedCrate>,
    crates: &mut BTreeMap<String, CrateRef>,
    env_cfg: &PlanEnv,
) -> Result<(Vec<String>, Vec<String>, String), String> {
    let mut roots = BTreeSet::new();
    roots.insert(registry_root(&run.command.package_dir()?, &env_cfg.cargo_home)?);
    let mut reads = BTreeSet::new();
    let run_out = run.out()?;
    for cmd in outputs.values() {
        if cmd.spec.env.get("OUT_DIR").map(String::as_str) != Some(run_out) {
            continue;
        }
        for dep in graph::ancestors(cmd, outputs)? {
            if let Some(dep_cmd) = outputs.get(&dep) {
                if let Some(fed) = dep_cmd.spec.env.get("OUT_DIR") {
                    if !fed.is_empty() {
                        reads.insert(fed.clone());
                        roots.insert(registry_root(
                            &dep_cmd.package_dir()?,
                            &env_cfg.cargo_home,
                        )?);
                    }
                }
            }
        }
    }
    let mut sources = Vec::new();
    let mut unpinned = BTreeSet::new();
    for root in roots {
        if let Some(arc) = crate_archive(&root, locked, &env_cfg.cargo_home) {
            let root_str = root.to_string_lossy().into_owned();
            crates.insert(root_str.clone(), arc);
            sources.push(root_str);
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
    let outputs = graph::command_outputs(commands, &env_cfg.target)?;
    let runs = script_runs(records)?;
    for run in &runs {
        if !run.answered(&env_cfg.answers) {
            let compiled_out = run.compiled();
            let compiled_cmd = outputs
                .get(&compiled_out)
                .ok_or_else(|| format!("unrecognized build script {}", run.command.program()))?;
            let real_marker = PathBuf::from(format!("{}.real", compiled_cmd.script.display()));
            if !real_marker.exists() {
                let pkg = run
                    .command
                    .spec
                    .env
                    .get("CARGO_PKG_NAME")
                    .map_or("?", String::as_str);
                return Err(format!("the build script of {pkg} did not run"));
            }
        }
    }

    let mut prebuilt = BTreeMap::new();
    for run in &runs {
        if run.answered(&env_cfg.answers) {
            prebuilt.insert(run.out()?.to_string(), format!("{}.tar", run.key));
        }
    }

    let locked = locked_archives(env_cfg);
    let DescribedPlan {
        units,
        crates,
        mounted,
    } = describe(records, commands, messages, &prebuilt, &locked, None, env_cfg)?;
    let mut ordered = graph::order_units(units)?;
    let detached = graph::detach_units(&mut ordered, &crates, &prebuilt)?;
    fs::write(records.join("detached.json"), detached.to_json_string())
        .map_err(|e| format!("write detached.json: {e}"))?;

    let plan = Plan {
        crates: crates.into_values().collect(),
        prebuilt: collect_prebuilt_outputs(mounted, &prebuilt),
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
    env_cfg: &PlanEnv,
) -> Result<(), String> {
    let outputs = graph::command_outputs(commands, &env_cfg.target)?;
    let runs = script_runs(records)?;

    let Some(WaveSelection {
        waiting,
        ready,
        required,
        served,
        asked,
        selected,
    }) = graph::select_wave(&outputs, &runs, env_cfg)?
    else {
        final_plan(records, commands, messages, env_cfg)?;
        fs::write(records.join("wave.json"), WavePlan::empty(true).to_json_string())
            .map_err(|e| format!("write wave.json: {e}"))?;
        return Ok(());
    };

    if ready.is_empty() && asked.is_empty() {
        let diff: BTreeSet<String> = required.difference(&served).cloned().collect();
        note_required(&diff, &outputs, &runs, env_cfg)?;
        for out in &diff {
            if let Some(parent) = Path::new(out).parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
        for run in waiting.values() {
            if let Some(parent) = Path::new(run.out()?).parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }

    let mut prebuilt = BTreeMap::new();
    for run in &runs {
        let ro = run.out()?;
        if !waiting.contains_key(ro) {
            prebuilt.insert(ro.to_string(), format!("{}.tar", run.key));
        }
    }

    let locked = locked_archives(env_cfg);
    let DescribedPlan {
        units,
        mut crates,
        mut mounted,
    } = describe(
        records,
        commands,
        messages,
        &prebuilt,
        &locked,
        Some(&selected),
        env_cfg,
    )?;
    let ordered = graph::order_units(units)?;

    let mut scripts = Vec::with_capacity(ready.len());
    for run in &ready {
        let (sources, reads, view) =
            script_reads(records, run, &outputs, &locked, &mut crates, env_cfg)?;
        mounted.extend(reads.iter().cloned());
        let prog_name = Path::new(run.command.program())
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        scripts.push(ScriptJob {
            command: run.command.raw_text.clone(),
            dir: run.command.package_dir()?.to_string_lossy().into_owned(),
            key: run.key.clone(),
            name: run.name(),
            out: run.out()?.to_string(),
            prebuilt: reads,
            program: ArtifactInput::new(&run.compiled(), &prog_name, Some(run.command.program())),
            sources,
            view,
        });
    }

    let serve: Vec<ServedUnit> = asked
        .iter()
        .map(|out| {
            let cmd = outputs[out];
            ServedUnit {
                name: cmd
                    .script
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                out: out.clone(),
                recorded: sha256::hex(cmd.raw_text.as_bytes()),
            }
        })
        .collect();

    let wave_plan = WavePlan {
        crates: crates.into_values().collect(),
        prebuilt: collect_prebuilt_outputs(mounted, &prebuilt),
        scripts,
        serve,
        supported: true,
        units: ordered,
    };
    fs::write(records.join("wave.json"), wave_plan.to_json_string())
        .map_err(|e| format!("write wave.json: {e}"))
}

fn mtime_ge(path: &Path, since: SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t >= since)
        .unwrap_or(false)
}

fn compiled(records: &Path, stamp: &Path) -> Result<Vec<CompiledUnit>, String> {
    let since = fs::metadata(stamp)
        .and_then(|m| m.modified())
        .map_err(|e| format!("stat {}: {e}", stamp.display()))?;
    let mut out = Vec::new();
    for marker in sorted_dir_files(records, |n| n.ends_with(".json.real"))? {
        if !mtime_ge(&marker, since) {
            continue;
        }
        let spec_path = PathBuf::from(marker.to_string_lossy().trim_end_matches(".real"));
        let cmd = CommandRecord::read(&spec_path)?;
        let failed = PathBuf::from(format!("{}.failed", spec_path.display())).exists();
        out.push(CompiledUnit {
            package_dir: cmd.package_dir()?,
            inputs: cmd.compiled_from(),
            failed,
        });
    }
    Ok(out)
}

pub fn work(records: &Path, stamp: &Path, env_cfg: &PlanEnv) -> Result<(), String> {
    let since = fs::metadata(stamp)
        .and_then(|m| m.modified())
        .map_err(|e| format!("stat {}: {e}", stamp.display()))?;
    let mut compiled_items = BTreeSet::new();
    if let Ok(rd) = fs::read_dir(records) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".json.real"))
                && mtime_ge(&p, since)
            {
                let spec_path = PathBuf::from(p.to_string_lossy().trim_end_matches(".real"));
                let cmd = CommandRecord::read(&spec_path)?;
                let origin = if cmd.package_dir()?.starts_with(&env_cfg.source) {
                    "workspace"
                } else {
                    "registry"
                };
                let script = if cmd
                    .values("--crate-name")
                    .first()
                    .is_some_and(|n| n.starts_with("build_script_"))
                {
                    ":script"
                } else {
                    ""
                };
                let pkg = cmd
                    .spec
                    .env
                    .get("CARGO_PKG_NAME")
                    .map_or("?", String::as_str);
                compiled_items.insert(format!("{origin}:{pkg}{script}"));
            }
        }
    }

    let messages = load_messages(records)?;
    let answered: BTreeSet<String> = script_runs(records)?
        .into_iter()
        .filter(|r| r.served())
        .filter_map(|r| r.out().ok().map(str::to_string))
        .collect();
    let mut ran_items = BTreeSet::new();
    for msg in &messages {
        if msg.get("reason").and_then(Value::as_str) != Some("build-script-executed") {
            continue;
        }
        let Some(out_dir) = msg.get("out_dir").and_then(Value::as_str) else {
            continue;
        };
        if answered.contains(out_dir) {
            continue;
        }
        let Some(out_parent) = Path::new(out_dir).parent() else {
            continue;
        };
        let stdout = [out_parent.join("run/stdout"), out_parent.join("output")]
            .into_iter()
            .find(|p| p.is_file());
        if !stdout.as_ref().is_some_and(|p| mtime_ge(p, since)) {
            continue;
        }
        let identity = msg.get("package_id").and_then(Value::as_str).unwrap_or("");
        let (head, tail) = identity.rsplit_once('#').unwrap_or((identity, identity));
        let name = if let Some((n, _)) = tail.split_once('@') {
            n
        } else {
            head.trim_end_matches('/')
                .rsplit_once('/')
                .map_or(head, |(_, n)| n)
        };
        let origin = if identity.starts_with("path+") {
            "workspace"
        } else {
            "registry"
        };
        ran_items.insert(format!("{origin}:{name}"));
    }

    let c_list: Vec<String> = compiled_items.into_iter().collect();
    let r_list: Vec<String> = ran_items.into_iter().collect();
    eprintln!(
        "rust planner work: compiled=[{}] ran=[{}]",
        c_list.join(","),
        r_list.join(",")
    );
    Ok(())
}

pub fn run_required(records: &Path, list_path: &Path, env_cfg: &PlanEnv) -> Result<(), String> {
    let text = fs::read_to_string(list_path)
        .map_err(|e| format!("read {}: {e}", list_path.display()))?;
    let pkgs: Vec<PathBuf> = text
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    match env_cfg.paths().required_sources(&pkgs) {
        None => fs::write(records.join("needs-source"), b"")
            .map_err(|e| format!("write needs-source: {e}"))?,
        Some(patterns) if !patterns.is_empty() => {
            let body: String = patterns.iter().map(|g| format!("{g}\n")).collect();
            fs::write(records.join("needs-source"), body)
                .map_err(|e| format!("write needs-source: {e}"))?;
        }
        Some(_) => {}
    }
    Ok(())
}

pub fn run_failed(records: &Path, stamp: &Path, env_cfg: &PlanEnv) -> Result<(), String> {
    let units = compiled(records, stamp)?;
    let mut named = env_cfg.paths().stubs_read(&units);
    let named_file = Path::new("/view/named");
    if named_file.is_file() {
        let trace_file = records.join("script-reads");
        match env_cfg
            .paths()
            .narrow_needed(&[], Some(&trace_file), named_file, true)
        {
            None => named.clear(),
            Some(traced) => {
                named.extend(traced);
                named = dedup_preserve_order(named);
            }
        }
    }
    let body: String = named.iter().map(|g| format!("{g}\n")).collect();
    fs::write(records.join("needs-source"), body).map_err(|e| format!("write needs-source: {e}"))
}

/// Returns 0 on success, 2 when partial planning needs a wider source view.
pub fn run_project(
    records: &Path,
    coverage: &str,
    stamp: &Path,
    env_cfg: &PlanEnv,
) -> Result<i32, String> {
    let commands = load_commands(records)?;
    let messages = load_messages(records)?;
    let stubs = if coverage == "partial" {
        env_cfg.paths().stubs_read(&compiled(records, stamp)?)
    } else {
        Vec::new()
    };
    let named_file = Path::new("/view/named");
    let wider = if coverage == "partial" && named_file.is_file() {
        let trace_file = records.join("script-reads");
        match env_cfg
            .paths()
            .narrow_needed(&messages, Some(&trace_file), named_file, false)
        {
            None => Some(("build script requires full source view".to_string(), None)),
            Some(traced) if !stubs.is_empty() || !traced.is_empty() => {
                let mut combined = stubs;
                combined.extend(traced);
                Some((
                    "build script requires a wider view".to_string(),
                    Some(dedup_preserve_order(combined)),
                ))
            }
            Some(_) => None,
        }
    } else if coverage == "partial" {
        if !stubs.is_empty() {
            Some(("a unit compiled over a stub".to_string(), Some(stubs)))
        } else {
            env_cfg.paths().needs_source(&messages)
        }
    } else {
        None
    };

    if let Some((reason, named)) = wider {
        eprintln!("Build script requires a wider view: {reason}");
        let body: String = named
            .unwrap_or_default()
            .iter()
            .map(|g| format!("{g}\n"))
            .collect();
        fs::write(records.join("needs-source"), body)
            .map_err(|e| format!("write needs-source: {e}"))?;
        return Ok(2);
    }

    final_plan(records, &commands, &messages, env_cfg)?;
    Ok(0)
}

pub fn run_wave(records: &Path, env_cfg: &PlanEnv) -> Result<(), String> {
    let commands = load_commands(records)?;
    let messages = load_messages(records)?;
    wave(records, &commands, &messages, env_cfg)
}
