//! Turn Cargo's recorded JSON invocations into the inputs of individual actions.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::json::{self, ActionSpec, Value};
use crate::package_files::{self, dedup_preserve_order, norm_path};
use crate::plan_inputs::{self, Paths};
use crate::registry::{self, LockedCrate};
use crate::sha256;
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

#[derive(Debug, Clone)]
pub struct CommandRecord {
    pub script: PathBuf,
    pub raw_text: String,
    pub spec: ActionSpec,
    flags: BTreeMap<String, Vec<String>>,
}

impl CommandRecord {
    pub fn from_parts(script: PathBuf, spec: ActionSpec, raw_text: String) -> Self {
        let args = if spec.argv.len() > 1 {
            &spec.argv[1..]
        } else {
            &[]
        };
        let mut flags: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (i, arg) in args.iter().enumerate() {
            if i + 1 < args.len() {
                flags
                    .entry(arg.clone())
                    .or_default()
                    .push(args[i + 1].clone());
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
        if self.spec.argv.len() > 1 {
            &self.spec.argv[1..]
        } else {
            &[]
        }
    }

    pub fn values(&self, flag: &str) -> &[String] {
        self.flags.get(flag).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn out(&self) -> &str {
        self.values("--out-dir")
            .first()
            .map(String::as_str)
            .unwrap_or("")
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
        let name = self.values("--crate-name").first().map(String::as_str).unwrap_or("");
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

pub fn load_commands(records: &Path) -> Result<Vec<CommandRecord>, String> {
    let mut paths: Vec<PathBuf> = fs::read_dir(records)
        .map_err(|e| format!("read_dir {}: {e}", records.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".json") && !RESERVED_JSON_FILES.contains(&n))
        })
        .collect();
    paths.sort();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        out.push(CommandRecord::read(&p)?);
    }
    Ok(out)
}

pub fn script_runs(records: &Path) -> Result<Vec<ScriptRun>, String> {
    let dir = records.join("scripts");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".json"))
        })
        .collect();
    paths.sort();
    let mut runs = Vec::with_capacity(paths.len());
    for p in paths {
        runs.push(ScriptRun::read(&p)?);
    }
    Ok(runs)
}

fn load_messages(records: &Path) -> Result<Vec<Value>, String> {
    let text = fs::read_to_string(records.join("cargo.jsonl"))
        .map_err(|e| format!("read cargo.jsonl: {e}"))?;
    let mut msgs = Vec::new();
    for line in text.lines() {
        if !line.trim().is_empty() {
            msgs.push(json::parse(line)?);
        }
    }
    Ok(msgs)
}

fn command_outputs<'a>(
    commands: &'a [CommandRecord],
    target: &Path,
) -> Result<BTreeMap<String, &'a CommandRecord>, String> {
    let mut outputs = BTreeMap::new();
    for cmd in commands {
        let out = cmd.out();
        if out.is_empty() {
            continue;
        }
        if outputs.contains_key(out) || !Path::new(out).starts_with(target) || !out.ends_with("/out")
        {
            return Err(format!("Cargo shares or owns the output directory {out}"));
        }
        outputs.insert(out.to_string(), cmd);
    }
    Ok(outputs)
}

fn command_paths(command: &CommandRecord) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for file in command.externs() {
        out.push((
            "file".to_string(),
            norm_path(Path::new(&file)).to_string_lossy().into_owned(),
        ));
    }
    let mut seen_searches = BTreeSet::new();
    for search in command.searches() {
        if !seen_searches.insert(search.as_str()) {
            continue;
        }
        let (kind, raw_path) = match search.split_once('=') {
            Some((k, p)) => (k, p),
            None => ("all", search.as_str()),
        };
        let joined = if Path::new(raw_path).is_absolute() {
            PathBuf::from(raw_path)
        } else {
            command.cwd().join(raw_path)
        };
        out.push((
            kind.to_string(),
            norm_path(&joined).to_string_lossy().into_owned(),
        ));
    }
    if let Some(out_dir) = command.spec.env.get("OUT_DIR") {
        if !out_dir.is_empty() {
            out.push((
                "generated".to_string(),
                norm_path(Path::new(out_dir)).to_string_lossy().into_owned(),
            ));
        }
    }
    for arg in command.args() {
        if arg.starts_with('@') {
            return Err("a compiler argument response file hides the input paths".to_string());
        }
    }
    Ok(out)
}

fn ancestors(
    command: &CommandRecord,
    outputs: &BTreeMap<String, &CommandRecord>,
) -> Result<Vec<String>, String> {
    let mut res = Vec::new();
    for (role, p) in command_paths(command)? {
        let out = if role == "file" {
            Path::new(&p)
                .parent()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            p
        };
        if outputs.contains_key(&out) && out != command.out() {
            res.push(out);
        }
    }
    Ok(res)
}

fn topo_sort(deps_map: &BTreeMap<String, BTreeSet<String>>) -> Result<Vec<String>, String> {
    // Every node appears after all its dependencies (matches Python TopologicalSorter.static_order).
    let mut in_deg: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (node, deps) in deps_map {
        in_deg.entry(node.clone()).or_insert(0);
        for dep in deps {
            in_deg.entry(dep.clone()).or_insert(0);
            *in_deg.entry(node.clone()).or_insert(0) += 1;
            dependents.entry(dep.clone()).or_default().push(node.clone());
        }
    }
    let mut ready: BTreeSet<String> = in_deg
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(k, _)| k.clone())
        .collect();
    let mut ordered = Vec::with_capacity(in_deg.len());
    while let Some(node) = ready.pop_first() {
        ordered.push(node.clone());
        if let Some(children) = dependents.get(&node) {
            for child in children {
                let d = in_deg.get_mut(child).unwrap();
                *d -= 1;
                if *d == 0 {
                    ready.insert(child.clone());
                }
            }
        }
    }
    if ordered.len() != in_deg.len() {
        return Err("a cycle in the recorded dependency graph".to_string());
    }
    Ok(ordered)
}

fn closure(
    outs: impl IntoIterator<Item = String>,
    outputs: &BTreeMap<String, &CommandRecord>,
) -> Result<BTreeSet<String>, String> {
    let mut seen = BTreeSet::new();
    let mut pending: Vec<String> = outs.into_iter().collect();
    while let Some(out) = pending.pop() {
        if seen.insert(out.clone()) {
            if let Some(cmd) = outputs.get(&out) {
                pending.extend(ancestors(cmd, outputs)?);
            }
        }
    }
    Ok(seen)
}

fn holding(
    outputs: &BTreeMap<String, &CommandRecord>,
    own: impl Fn(&CommandRecord) -> bool,
) -> Result<BTreeSet<String>, String> {
    let mut reads: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (out, cmd) in outputs {
        reads.insert(out.clone(), ancestors(cmd, outputs)?.into_iter().collect());
    }
    let mut held = BTreeSet::new();
    for out in topo_sort(&reads)? {
        if let Some(cmd) = outputs.get(&out) {
            if own(cmd) && reads[&out].iter().all(|d| held.contains(d)) {
                held.insert(out);
            }
        }
    }
    Ok(held)
}

pub fn check_config(env_cfg: &PlanEnv) -> Result<(), String> {
    for directory in [
        env_cfg.source.join(".cargo"),
        env_cfg.cargo_home.clone(),
        PathBuf::from("/.cargo"),
    ] {
        let config = ["config", "config.toml"]
            .into_iter()
            .map(|n| directory.join(n))
            .find(|p| p.is_file());
        let Some(cfg_path) = config else {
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
                        if LAUNCHER.iter().any(|needle| contains_bytes(&bytes, needle.as_bytes())) {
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
        .map_err(|e| format!("write launcher-readers: {e}"))?;
    Ok(())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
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

pub fn without_launcher(command: &CommandRecord, readers: &[PathBuf]) -> String {
    if let Ok(pkg_dir) = command.package_dir() {
        if readers.iter().any(|r| r.starts_with(&pkg_dir)) {
            return command.raw_text.clone();
        }
    }
    let mut spec = command.spec.clone();
    for key in LAUNCHER {
        spec.env.remove(*key);
    }
    let mut s = spec.to_canonical_json();
    s.push('\n');
    s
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
) -> Option<Value> {
    let parent = root.parent()?;
    let grandparent = parent.parent()?;
    if grandparent != cargo_home.join("registry/src") {
        return None;
    }
    let parent_name = parent.file_name()?.to_str()?;
    if !parent_name.starts_with("index.crates.io-") {
        return None;
    }
    let root_name = root.file_name()?.to_str()?;
    let crate_info = locked.get(root_name)?;
    let mut obj = BTreeMap::new();
    obj.insert("checksum".to_string(), Value::Str(crate_info.checksum.clone()));
    obj.insert("name".to_string(), Value::Str(crate_info.name.clone()));
    obj.insert(
        "path".to_string(),
        Value::Str(root.to_string_lossy().into_owned()),
    );
    obj.insert("version".to_string(), Value::Str(crate_info.version.clone()));
    Some(Value::Object(obj))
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
    if file.exists() {
        return Ok(file.to_string_lossy().into_owned());
    }
    tar::write_archive(&file, &names).map_err(|e| format!("write tar {}: {e}", file.display()))?;
    Ok(file.to_string_lossy().into_owned())
}

fn artifact_input(output: &str, name: &str, path: Option<&str>) -> Value {
    let mut obj = BTreeMap::new();
    obj.insert("name".to_string(), Value::Str(name.to_string()));
    obj.insert("output".to_string(), Value::Str(output.to_string()));
    let full = match path {
        Some(p) => p.to_string(),
        None => Path::new(output)
            .join(name)
            .to_string_lossy()
            .into_owned(),
    };
    obj.insert("path".to_string(), Value::Str(full));
    Value::Object(obj)
}

fn compiler_inputs(
    command: &CommandRecord,
    outputs: &BTreeMap<String, &CommandRecord>,
    files: &BTreeMap<String, BTreeSet<String>>,
    prebuilt: &BTreeMap<String, String>,
    target: &Path,
) -> Result<(BTreeMap<String, BTreeSet<String>>, BTreeSet<PathBuf>, BTreeSet<String>), String> {
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut generated: BTreeSet<PathBuf> = BTreeSet::new();
    let mut reads: BTreeSet<String> = BTreeSet::new();

    for (role, name) in command_paths(command)? {
        let parent = if role == "file" {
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
            let mut names = BTreeSet::new();
            if role == "file" {
                if let Some(base) = Path::new(&name).file_name() {
                    names.insert(base.to_string_lossy().into_owned());
                }
            } else {
                for n in &available {
                    if n.ends_with(".so") || n.ends_with(".a") {
                        names.insert(n.clone());
                    }
                }
                let suffix = if command.links() { ".rlib" } else { ".rmeta" };
                for n in &available {
                    if n.ends_with(suffix) {
                        names.insert(n.clone());
                    }
                }
                for n in &available {
                    if let Some(stem) = n.strip_suffix(".rlib") {
                        if !available.contains(&format!("{stem}.rmeta")) {
                            names.insert(n.clone());
                        }
                    }
                }
            }
            if !names.is_subset(&available) {
                return Err(format!("the plan does not own {name}"));
            }
            edges.entry(parent).or_default().extend(names);
            continue;
        }
        let path = PathBuf::from(&name);
        if path.starts_with(target) {
            let found_pre = path
                .ancestors()
                .map(|p| p.to_string_lossy().into_owned())
                .find(|s| prebuilt.contains_key(s));
            if let Some(out) = found_pre {
                reads.insert(out);
                continue;
            }
            if !path.exists() && (role == "file" || role == "generated") {
                return Err(format!("missing planned input {}", path.display()));
            }
            if path.is_dir() || path.is_file() {
                generated.insert(path);
            }
        }
    }
    Ok((edges, generated, reads))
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
    units: BTreeMap<String, BTreeMap<String, Value>>,
    crates: BTreeMap<String, Value>,
    mounted: BTreeSet<String>,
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
    let outputs = command_outputs(commands, &env_cfg.target)?;
    let artifacts: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("reason").and_then(Value::as_str) == Some("compiler-artifact"))
        .collect();

    let mut scripts: BTreeSet<String> = BTreeSet::new();
    for m in &artifacts {
        let is_custom = m
            .get("target")
            .and_then(|t| t.get("kind"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("custom-build")));
        if is_custom {
            if let Some(fns) = m.get("filenames").and_then(Value::as_array) {
                for p in fns {
                    if let Some(parent) = p.as_str().and_then(|s| Path::new(s).parent()) {
                        scripts.insert(parent.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }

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

    let mut files: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for out in outputs.keys() {
        let p = Path::new(out);
        if p.is_dir() {
            let mut set = BTreeSet::new();
            if let Ok(rd) = fs::read_dir(p) {
                for entry in rd.flatten() {
                    let ep = entry.path();
                    if ep.is_file() {
                        let fname = entry.file_name().to_string_lossy().into_owned();
                        if !fname.ends_with(".d") {
                            set.insert(fname);
                        }
                    }
                }
            }
            files.insert(out.clone(), set);
        }
    }

    let mut tests: BTreeMap<String, PathBuf> = BTreeMap::new();
    if selected.is_none() {
        for m in &artifacts {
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
    }

    let mut runners: BTreeMap<String, &CommandRecord> = BTreeMap::new();
    for c in commands {
        if c.kind() == "run" {
            let resolved = fs::canonicalize(c.program())
                .unwrap_or_else(|_| norm_path(Path::new(c.program())));
            runners.insert(resolved.to_string_lossy().into_owned(), c);
        }
    }

    let mut bins: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut units: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    let readers = launcher_readers(&env_cfg.boot);
    let mut crates: BTreeMap<String, Value> = BTreeMap::new();
    let mut mounted: BTreeSet<String> = BTreeSet::new();
    let mut manifests: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();

    for cmd in &chosen {
        let external = cmd.external(&env_cfg.source);
        let text = &cmd.raw_text;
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
            "doctest"
        } else if tests.contains_key(out) {
            "test"
        } else {
            "lib"
        };
        let mut finals = Vec::new();
        if kind == "lib" && !external {
            if let Some(out_files) = files.get(out) {
                let stamp = Path::new(out)
                    .parent()
                    .and_then(Path::file_name)
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let dash_stamp = format!("-{stamp}");
                let any_stamped = out_files.iter().any(|f| f.contains(&dash_stamp));
                let top = PathBuf::from(out.split("/build/").next().unwrap_or(out));
                for file in out_files {
                    if file.ends_with(".rmeta") {
                        continue;
                    }
                    if !file.contains(&dash_stamp) && any_stamped {
                        continue;
                    }
                    let mut published = top.join(file.replacen(&dash_stamp, "", 1));
                    if !file.contains('.') && !published.is_file() {
                        let bin_name = cmd
                            .spec
                            .env
                            .get("CARGO_BIN_NAME")
                            .map(String::as_str)
                            .unwrap_or(file.as_str());
                        published = top.join(bin_name);
                    }
                    if published.is_file() {
                        let pub_str = published.to_string_lossy().into_owned();
                        let mut fm = BTreeMap::new();
                        fm.insert("name".to_string(), Value::Str(file.clone()));
                        fm.insert("path".to_string(), Value::Str(pub_str.clone()));
                        finals.push(Value::Object(fm));
                        bins.insert(pub_str, (out.to_string(), file.clone()));
                    }
                }
            }
        }
        let prog_name = Path::new(cmd.program())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let plain = external && cmd.kind() == "rustc" && prog_name != "clippy-driver";
        let cmd_text = if plain {
            without_launcher(cmd, &readers)
        } else {
            text.clone()
        };
        let unit_key = if !out.is_empty() {
            out.to_string()
        } else {
            cmd.script
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };

        let mut u = BTreeMap::new();
        u.insert("clippy".to_string(), Value::Bool(prog_name == "clippy-driver"));
        u.insert("command".to_string(), Value::Str(cmd_text));
        u.insert(
            "dir".to_string(),
            Value::Str(cmd.package_dir()?.to_string_lossy().into_owned()),
        );
        u.insert("external".to_string(), Value::Bool(external));
        u.insert(
            "files".to_string(),
            Value::Array(
                package_files(cmd, &mut manifests, &env_cfg.source)
                    .into_iter()
                    .map(Value::Str)
                    .collect(),
            ),
        );
        u.insert("finals".to_string(), Value::Array(finals));
        u.insert("kind".to_string(), Value::Str(kind.to_string()));
        u.insert("name".to_string(), Value::Str(name));
        u.insert("out".to_string(), Value::Str(out.to_string()));
        u.insert("package".to_string(), Value::Str(package));
        u.insert("recorded".to_string(), Value::Str(sha256::hex(text.as_bytes())));
        u.insert("root".to_string(), Value::Str(crate_root(cmd, &env_cfg.source)));
        u.insert(
            "script".to_string(),
            Value::Str(cmd.script.to_string_lossy().into_owned()),
        );
        units.insert(unit_key, u);
    }

    let unit_keys: BTreeSet<String> = units.keys().cloned().collect();
    for cmd in &chosen {
        let key = if !cmd.out().is_empty() {
            cmd.out().to_string()
        } else {
            cmd.script
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let (edges, mut generated, reads) =
            compiler_inputs(cmd, &outputs, &files, prebuilt, &env_cfg.target)?;
        if let Some(missing) = edges.keys().find(|k| !unit_keys.contains(*k)) {
            let uname = units[&key]["name"].as_str().unwrap_or("");
            return Err(format!("{uname} reads {missing}, which the plan does not build"));
        }

        let is_external = units[&key]["external"].as_bool().unwrap_or(false);
        let mut sources = Vec::new();
        if is_external {
            let root = registry_root(&cmd.package_dir()?, &env_cfg.cargo_home)?;
            let archived = if cmd.kind() == "rustc" {
                crate_archive(&root, locked, &env_cfg.cargo_home)
            } else {
                None
            };
            if let Some(arc) = archived {
                let root_str = root.to_string_lossy().into_owned();
                crates.insert(root_str.clone(), arc);
                sources.push(Value::Str(root_str));
            } else {
                generated.insert(root);
            }
        }
        mounted.extend(reads.iter().cloned());

        let mut helpers = Vec::new();
        let mut helper_outs = BTreeSet::new();
        for (ename, epath) in &cmd.spec.env {
            if !ename.starts_with("CARGO_BIN_EXE_") {
                continue;
            }
            let Some((hout, hfile)) = bins.get(epath) else {
                return Err(format!("unowned Cargo binary {epath}"));
            };
            if hout != &key {
                helper_outs.insert(hout.clone());
                helpers.push(artifact_input(hout, hfile, Some(epath)));
            }
        }

        let mut deps: BTreeSet<String> = edges.keys().cloned().collect();
        deps.extend(helper_outs);

        let mut inputs_arr = Vec::new();
        for (p, names) in &edges {
            for f in names {
                inputs_arr.push(artifact_input(p, f, None));
            }
        }

        let view_tar = archive(records, &generated)?;
        let unit_kind = units[&key]["kind"].as_str().unwrap_or("").to_string();

        let mut runner_script = String::new();
        let mut executable_name = String::new();
        let mut runtime_dyn = Vec::new();
        let mut runtime_view = String::new();
        let mut runtime_prebuilt: Vec<Value> = Vec::new();
        let mut runtime_tmp = String::new();

        if unit_kind == "test" {
            let executable = tests
                .get(cmd.out())
                .ok_or_else(|| format!("missing test executable for {}", cmd.out()))?;
            let resolved_exe = fs::canonicalize(executable)
                .unwrap_or_else(|_| norm_path(executable))
                .to_string_lossy()
                .into_owned();
            let runner = runners.remove(&resolved_exe).ok_or_else(|| {
                format!("Cargo did not report running {}", executable.display())
            })?;
            // Mark `harness = false` test binaries (compiled without `--test`) so
            // `/w/unit run` executes them directly without probing `libtest --list`.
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
            if !tmp.is_empty() && !norm_path(Path::new(&tmp)).starts_with(&env_cfg.target) {
                return Err(
                    "Cargo supplied a test temporary directory outside the target tree".to_string(),
                );
            }
            let mut runtime_paths: BTreeSet<PathBuf> = BTreeSet::new();
            let mut loaded: BTreeSet<String> = BTreeSet::new();
            if let Some(out_dir) = cmd.spec.env.get("OUT_DIR") {
                if !out_dir.is_empty() {
                    if prebuilt.contains_key(out_dir) {
                        loaded.insert(out_dir.clone());
                    } else {
                        runtime_paths.insert(PathBuf::from(out_dir));
                    }
                }
            }
            if is_external {
                runtime_paths.insert(registry_root(&cmd.package_dir()?, &env_cfg.cargo_home)?);
            }
            if let Some(ld) = runner.spec.env.get("LD_LIBRARY_PATH") {
                for search in ld.split(':') {
                    if search.is_empty() {
                        continue;
                    }
                    let path = Path::new(search);
                    if edges.contains_key(search) {
                        if let Some(fset) = files.get(search) {
                            for f in fset {
                                if f.contains(".so") {
                                    runtime_dyn.push(artifact_input(search, f, None));
                                }
                            }
                        }
                    } else if let Some(pre) = path
                        .ancestors()
                        .map(|p| p.to_string_lossy().into_owned())
                        .find(|s| prebuilt.contains_key(s))
                    {
                        loaded.insert(pre);
                    } else if path.starts_with(&env_cfg.target) && path.is_dir() {
                        if let Ok(rd) = fs::read_dir(path) {
                            for entry in rd.flatten() {
                                let ep = entry.path();
                                if entry.file_name().to_string_lossy().contains(".so") {
                                    runtime_paths.insert(ep);
                                }
                            }
                        }
                    }
                }
            }
            mounted.extend(loaded.iter().cloned());
            runner_script = runner.script.to_string_lossy().into_owned();
            executable_name = executable
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            runtime_view = archive(records, &runtime_paths)?;
            runtime_prebuilt = loaded.into_iter().map(Value::Str).collect();
            runtime_tmp = tmp;
        }

        let u = units.get_mut(&key).unwrap();
        u.insert(
            "deps".to_string(),
            Value::Array(deps.into_iter().map(Value::Str).collect()),
        );
        u.insert("executable".to_string(), Value::Str(executable_name));
        u.insert("helpers".to_string(), Value::Array(helpers));
        u.insert("inputs".to_string(), Value::Array(inputs_arr));
        u.insert(
            "prebuilt".to_string(),
            Value::Array(reads.into_iter().map(Value::Str).collect()),
        );
        u.insert("runner".to_string(), Value::Str(runner_script));
        u.insert("runtime".to_string(), Value::Array(runtime_dyn));
        u.insert("runtimePrebuilt".to_string(), Value::Array(runtime_prebuilt));
        u.insert("runtimeTmp".to_string(), Value::Str(runtime_tmp));
        u.insert("runtimeView".to_string(), Value::Str(runtime_view));
        u.insert("sources".to_string(), Value::Array(sources));
        u.insert("view".to_string(), Value::Str(view_tar));
    }

    if selected.is_none() && !runners.is_empty() {
        return Err("Cargo ran targets that were absent from the recorded plan".to_string());
    }
    Ok(DescribedPlan {
        units,
        crates,
        mounted,
    })
}

fn in_order(units: BTreeMap<String, BTreeMap<String, Value>>) -> Result<Vec<BTreeMap<String, Value>>, String> {
    let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (key, u) in &units {
        let deps: BTreeSet<String> = u
            .get("deps")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        graph.insert(key.clone(), deps);
    }
    let order = topo_sort(&graph)?;
    let mut map = units;
    let mut out = Vec::with_capacity(order.len());
    for key in order {
        if let Some(u) = map.remove(&key) {
            out.push(u);
        }
    }
    Ok(out)
}

fn detach(
    records: &Path,
    ordered: &mut [BTreeMap<String, Value>],
    crates: &BTreeMap<String, Value>,
    prebuilt: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut detached_outs: BTreeSet<String> = BTreeSet::new();
    for unit in ordered.iter_mut() {
        let is_ext = unit.get("external").and_then(Value::as_bool).unwrap_or(false);
        let is_lib = unit.get("kind").and_then(Value::as_str) == Some("lib");
        let is_clippy = unit.get("clippy").and_then(Value::as_bool).unwrap_or(false);
        let has_view = !unit
            .get("view")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty();
        let all_deps_detached = unit
            .get("deps")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .all(|d| detached_outs.contains(d))
            });
        let det = is_ext && is_lib && !is_clippy && !has_view && all_deps_detached;
        unit.insert("detached".to_string(), Value::Bool(det));
        if det {
            if let Some(out) = unit.get("out").and_then(Value::as_str) {
                detached_outs.insert(out.to_string());
            }
        }
    }

    let mut detached_map: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    let mut det_graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for unit in ordered.iter() {
        if unit.get("detached").and_then(Value::as_bool) == Some(true) {
            if let Some(out) = unit.get("out").and_then(Value::as_str) {
                let deps: BTreeSet<String> = unit
                    .get("deps")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                det_graph.insert(out.to_string(), deps);
                detached_map.insert(out.to_string(), unit.clone());
            }
        }
    }
    let det_order = topo_sort(&det_graph)?;
    let det_units: Vec<BTreeMap<String, Value>> = det_order
        .into_iter()
        .filter_map(|out| detached_map.remove(&out))
        .collect();

    let mut reads_set: BTreeSet<(String, String)> = BTreeSet::new();
    for unit in ordered.iter() {
        if let Some(inputs) = unit.get("inputs").and_then(Value::as_array) {
            for inp in inputs {
                if let (Some(out), Some(name)) = (
                    inp.get("output").and_then(Value::as_str),
                    inp.get("name").and_then(Value::as_str),
                ) {
                    if detached_outs.contains(out) {
                        reads_set.insert((out.to_string(), name.to_string()));
                    }
                }
            }
        }
    }

    let mut det_crate_paths = BTreeSet::new();
    let mut det_pre_paths = BTreeSet::new();
    for unit in &det_units {
        if let Some(srcs) = unit.get("sources").and_then(Value::as_array) {
            for s in srcs {
                if let Some(p) = s.as_str() {
                    det_crate_paths.insert(p.to_string());
                }
            }
        }
        if let Some(pres) = unit.get("prebuilt").and_then(Value::as_array) {
            for p in pres {
                if let Some(s) = p.as_str() {
                    det_pre_paths.insert(s.to_string());
                }
            }
        }
    }

    let mut plan = BTreeMap::new();
    plan.insert(
        "crates".to_string(),
        Value::Array(
            det_crate_paths
                .into_iter()
                .filter_map(|p| crates.get(&p).cloned())
                .collect(),
        ),
    );
    plan.insert(
        "prebuilt".to_string(),
        Value::Array(
            det_pre_paths
                .into_iter()
                .filter_map(|p| {
                    let arc = prebuilt.get(&p)?;
                    let mut m = BTreeMap::new();
                    m.insert("archive".to_string(), Value::Str(arc.clone()));
                    m.insert("path".to_string(), Value::Str(p));
                    Some(Value::Object(m))
                })
                .collect(),
        ),
    );
    plan.insert(
        "reads".to_string(),
        Value::Array(
            reads_set
                .into_iter()
                .map(|(output, name)| {
                    let mut m = BTreeMap::new();
                    m.insert("name".to_string(), Value::Str(name));
                    m.insert("output".to_string(), Value::Str(output));
                    Value::Object(m)
                })
                .collect(),
        ),
    );
    plan.insert(
        "units".to_string(),
        Value::Array(det_units.into_iter().map(Value::Object).collect()),
    );

    fs::write(
        records.join("detached.json"),
        Value::Object(plan).to_json_string(),
    )
    .map_err(|e| format!("write detached.json: {e}"))?;
    Ok(())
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
    crates: &mut BTreeMap<String, Value>,
    env_cfg: &PlanEnv,
) -> Result<(Vec<Value>, Vec<Value>, String), String> {
    let mut roots = BTreeSet::new();
    roots.insert(registry_root(&run.command.package_dir()?, &env_cfg.cargo_home)?);
    let mut reads = BTreeSet::new();
    let run_out = run.out()?;
    for cmd in outputs.values() {
        if cmd.spec.env.get("OUT_DIR").map(String::as_str) != Some(run_out) {
            continue;
        }
        for dep in ancestors(cmd, outputs)? {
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
            sources.push(Value::Str(root_str));
        } else {
            unpinned.insert(root);
        }
    }
    let view = archive(records, &unpinned)?;
    Ok((
        sources,
        reads.into_iter().map(Value::Str).collect(),
        view,
    ))
}

pub fn final_plan(
    records: &Path,
    commands: &[CommandRecord],
    messages: &[Value],
    env_cfg: &PlanEnv,
) -> Result<(), String> {
    let outputs = command_outputs(commands, &env_cfg.target)?;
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
                    .map(String::as_str)
                    .unwrap_or("?");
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
    let mut ordered = in_order(units)?;
    detach(records, &mut ordered, &crates, &prebuilt)?;

    let mut plan = BTreeMap::new();
    plan.insert(
        "crates".to_string(),
        Value::Array(crates.into_values().collect()),
    );
    plan.insert(
        "prebuilt".to_string(),
        Value::Array(
            mounted
                .into_iter()
                .filter_map(|p| {
                    let arc = prebuilt.get(&p)?;
                    let mut m = BTreeMap::new();
                    m.insert("archive".to_string(), Value::Str(arc.clone()));
                    m.insert("path".to_string(), Value::Str(p));
                    Some(Value::Object(m))
                })
                .collect(),
        ),
    );
    plan.insert("supported".to_string(), Value::Bool(true));
    plan.insert(
        "units".to_string(),
        Value::Array(ordered.into_iter().map(Value::Object).collect()),
    );

    fs::write(
        records.join("plan.json"),
        Value::Object(plan).to_json_string(),
    )
    .map_err(|e| format!("write plan.json: {e}"))?;
    Ok(())
}

pub fn wave(
    records: &Path,
    commands: &[CommandRecord],
    messages: &[Value],
    env_cfg: &PlanEnv,
) -> Result<(), String> {
    let outputs = command_outputs(commands, &env_cfg.target)?;
    let runs = script_runs(records)?;
    for run in &runs {
        if !outputs.contains_key(&run.compiled()) {
            return Err(format!(
                "unrecognized build script {}",
                run.command.program()
            ));
        }
    }
    let mut waiting: BTreeMap<String, &ScriptRun> = BTreeMap::new();
    for run in &runs {
        if !run.answered(&env_cfg.answers) {
            waiting.insert(run.out()?.to_string(), run);
        }
    }
    let final_set = holding(&outputs, |cmd| {
        cmd.spec
            .env
            .get("OUT_DIR")
            .is_none_or(|o| !waiting.contains_key(o))
    })?;
    let alone_set = holding(&outputs, |cmd| cmd.external(&env_cfg.source))?;
    let settled: BTreeSet<String> = final_set.intersection(&alone_set).cloned().collect();

    let mut ready: Vec<&ScriptRun> = Vec::new();
    for run in waiting.values() {
        let run_out = run.out()?;
        let mut told = true;
        for cmd in outputs.values() {
            if cmd.spec.env.get("OUT_DIR").map(String::as_str) != Some(run_out) {
                continue;
            }
            for dep in ancestors(cmd, &outputs)? {
                if let Some(dep_cmd) = outputs.get(&dep) {
                    if dep_cmd
                        .spec
                        .env
                        .get("OUT_DIR")
                        .is_some_and(|o| waiting.contains_key(o))
                    {
                        told = false;
                        break;
                    }
                }
            }
            if !told {
                break;
            }
        }
        let kept = env_cfg.answers.join(format!("{}.pass", run.key)).exists();
        if run.command.external(&env_cfg.source)
            && settled.contains(&run.compiled())
            && told
            && !kept
        {
            ready.push(*run);
        }
    }

    if waiting.is_empty() {
        final_plan(records, commands, messages, env_cfg)?;
        fs::write(
            records.join("wave.json"),
            "{\"crates\":[],\"scripts\":[],\"serve\":[],\"supported\":true,\"units\":[]}",
        )
        .map_err(|e| format!("write wave.json: {e}"))?;
        return Ok(());
    }

    let left: Vec<&ScriptRun> = waiting
        .values()
        .copied()
        .filter(|run| {
            ready.is_empty()
                || !run.command.external(&env_cfg.source)
                || env_cfg.answers.join(format!("{}.pass", run.key)).exists()
        })
        .collect();
    let required = closure(left.iter().map(|r| r.compiled()), &outputs)?;
    let waiting_compiled: BTreeSet<String> = waiting.values().map(|r| r.compiled()).collect();
    let served: BTreeSet<String> = required
        .intersection(&settled)
        .filter(|o| !waiting_compiled.contains(*o))
        .cloned()
        .collect();
    let asked: BTreeSet<String> = served
        .iter()
        .filter(|out| {
            !PathBuf::from(format!("{}.served", outputs[*out].script.display())).exists()
        })
        .cloned()
        .collect();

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
    let mut seeds: Vec<String> = ready.iter().map(|r| r.compiled()).collect();
    seeds.extend(asked.iter().cloned());
    let selected = closure(seeds, &outputs)?;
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
    let ordered = in_order(units)?;

    let mut scripts_arr = Vec::new();
    for run in &ready {
        let (sources, reads, view) =
            script_reads(records, run, &outputs, &locked, &mut crates, env_cfg)?;
        for r in &reads {
            if let Some(s) = r.as_str() {
                mounted.insert(s.to_string());
            }
        }
        let prog_name = Path::new(run.command.program())
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut s_obj = BTreeMap::new();
        s_obj.insert("command".to_string(), Value::Str(run.command.raw_text.clone()));
        s_obj.insert(
            "dir".to_string(),
            Value::Str(run.command.package_dir()?.to_string_lossy().into_owned()),
        );
        s_obj.insert("key".to_string(), Value::Str(run.key.clone()));
        s_obj.insert("name".to_string(), Value::Str(run.name()));
        s_obj.insert("out".to_string(), Value::Str(run.out()?.to_string()));
        s_obj.insert("prebuilt".to_string(), Value::Array(reads));
        s_obj.insert(
            "program".to_string(),
            artifact_input(&run.compiled(), &prog_name, Some(run.command.program())),
        );
        s_obj.insert("sources".to_string(), Value::Array(sources));
        s_obj.insert("view".to_string(), Value::Str(view));
        scripts_arr.push(Value::Object(s_obj));
    }

    let mut serve_arr = Vec::new();
    for out in &asked {
        let cmd = outputs[out];
        let mut s_obj = BTreeMap::new();
        s_obj.insert(
            "name".to_string(),
            Value::Str(
                cmd.script
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
        );
        s_obj.insert("out".to_string(), Value::Str(out.clone()));
        s_obj.insert(
            "recorded".to_string(),
            Value::Str(sha256::hex(cmd.raw_text.as_bytes())),
        );
        serve_arr.push(Value::Object(s_obj));
    }

    let mut wave_obj = BTreeMap::new();
    wave_obj.insert(
        "crates".to_string(),
        Value::Array(crates.into_values().collect()),
    );
    wave_obj.insert(
        "prebuilt".to_string(),
        Value::Array(
            mounted
                .into_iter()
                .filter_map(|p| {
                    let arc = prebuilt.get(&p)?;
                    let mut m = BTreeMap::new();
                    m.insert("archive".to_string(), Value::Str(arc.clone()));
                    m.insert("path".to_string(), Value::Str(p));
                    Some(Value::Object(m))
                })
                .collect(),
        ),
    );
    wave_obj.insert("scripts".to_string(), Value::Array(scripts_arr));
    wave_obj.insert("serve".to_string(), Value::Array(serve_arr));
    wave_obj.insert("supported".to_string(), Value::Bool(true));
    wave_obj.insert(
        "units".to_string(),
        Value::Array(ordered.into_iter().map(Value::Object).collect()),
    );

    fs::write(
        records.join("wave.json"),
        Value::Object(wave_obj).to_json_string(),
    )
    .map_err(|e| format!("write wave.json: {e}"))?;
    Ok(())
}

fn mtime_ge(path: &Path, since: SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t >= since)
        .unwrap_or(false)
}

fn compiled(records: &Path, stamp: &Path) -> Result<Vec<(PathBuf, Option<Vec<PathBuf>>, bool)>, String> {
    let since = fs::metadata(stamp)
        .and_then(|m| m.modified())
        .map_err(|e| format!("stat {}: {e}", stamp.display()))?;
    let mut markers: Vec<PathBuf> = fs::read_dir(records)
        .map_err(|e| format!("read_dir {}: {e}", records.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".json.real"))
        })
        .collect();
    markers.sort();
    let mut out = Vec::new();
    for marker in markers {
        if !mtime_ge(&marker, since) {
            continue;
        }
        let spec_path = PathBuf::from(marker.to_string_lossy().trim_end_matches(".real"));
        let cmd = CommandRecord::read(&spec_path)?;
        let failed = PathBuf::from(format!("{}.failed", spec_path.display())).exists();
        out.push((cmd.package_dir()?, cmd.compiled_from(), failed));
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
                    .map(String::as_str)
                    .unwrap_or("?");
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
        let (head, tail) = match identity.rsplit_once('#') {
            Some((h, t)) => (h, t),
            None => (identity, identity),
        };
        let name = if let Some((n, _)) = tail.split_once('@') {
            n
        } else {
            head.trim_end_matches('/')
                .rsplit_once('/')
                .map(|(_, n)| n)
                .unwrap_or(head)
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
    let named = env_cfg.paths().required_sources(&pkgs);
    match named {
        None => {
            fs::write(records.join("needs-source"), b"")
                .map_err(|e| format!("write needs-source: {e}"))?;
        }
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
    fs::write(records.join("needs-source"), body)
        .map_err(|e| format!("write needs-source: {e}"))?;
    Ok(())
}

/// Returns 0 on success, 2 when partial planning needs a wider source view, 1 on unsupported/error.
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
    let wider: Option<(String, Option<Vec<String>>)> = if coverage == "partial" && named_file.is_file()
    {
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
