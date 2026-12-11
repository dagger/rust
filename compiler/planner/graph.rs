//! Dependency graph algorithms: topological ordering, reachability, wave selection, and detachment.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::package_files::norm_path;
use crate::plan::{CommandRecord, PlanEnv, ScriptRun};
use crate::schema::{CrateRef, DetachedPlan, DetachedRead, PrebuiltOutput, Unit, UnitKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRole {
    File,
    Search,
    Generated,
}

pub fn command_outputs<'a>(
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

pub fn command_paths(command: &CommandRecord) -> Result<Vec<(PathRole, String)>, String> {
    let mut out = Vec::new();
    for file in command.externs() {
        out.push((
            PathRole::File,
            norm_path(Path::new(&file)).to_string_lossy().into_owned(),
        ));
    }
    let mut seen_searches = BTreeSet::new();
    for search in command.searches() {
        if !seen_searches.insert(search.as_str()) {
            continue;
        }
        let raw_path = match search.split_once('=') {
            Some((_, p)) => p,
            None => search.as_str(),
        };
        let joined = if Path::new(raw_path).is_absolute() {
            PathBuf::from(raw_path)
        } else {
            command.cwd().join(raw_path)
        };
        out.push((
            PathRole::Search,
            norm_path(&joined).to_string_lossy().into_owned(),
        ));
    }
    if let Some(out_dir) = command.spec.env.get("OUT_DIR") {
        if !out_dir.is_empty() {
            out.push((
                PathRole::Generated,
                norm_path(Path::new(out_dir)).to_string_lossy().into_owned(),
            ));
        }
    }
    if command.args().iter().any(|arg| arg.starts_with('@')) {
        return Err("a compiler argument response file hides the input paths".to_string());
    }
    Ok(out)
}

pub fn ancestors(
    command: &CommandRecord,
    outputs: &BTreeMap<String, &CommandRecord>,
) -> Result<Vec<String>, String> {
    let mut res = Vec::new();
    for (role, p) in command_paths(command)? {
        let out = if role == PathRole::File {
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

/// Deterministic Kahn topological sort: every dependency precedes its dependents.
pub fn topo_sort(deps_map: &BTreeMap<String, BTreeSet<String>>) -> Result<Vec<String>, String> {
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
                if let Some(d) = in_deg.get_mut(child) {
                    *d -= 1;
                    if *d == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }
    if ordered.len() != in_deg.len() {
        return Err("a cycle in the recorded dependency graph".to_string());
    }
    Ok(ordered)
}

pub fn closure(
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

/// Maximal downward-closed subset of `outputs` whose members all satisfy `own`.
pub fn holding(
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

pub fn order_units(mut units: BTreeMap<String, Unit>) -> Result<Vec<Unit>, String> {
    let graph: BTreeMap<String, BTreeSet<String>> = units
        .iter()
        .map(|(k, u)| (k.clone(), u.deps.iter().cloned().collect()))
        .collect();
    let order = topo_sort(&graph)?;
    let mut out = Vec::with_capacity(order.len());
    for key in order {
        if let Some(u) = units.remove(&key) {
            out.push(u);
        }
    }
    Ok(out)
}

/// Mark workspace-independent third-party library units as detached and assemble `DetachedPlan`.
pub fn detach_units(
    ordered: &mut [Unit],
    crates: &BTreeMap<String, CrateRef>,
    prebuilt: &BTreeMap<String, String>,
) -> Result<DetachedPlan, String> {
    let mut detached_outs = BTreeSet::new();
    for unit in ordered.iter_mut() {
        let det = unit.external
            && unit.kind == UnitKind::Lib
            && !unit.clippy
            && unit.view.is_empty()
            && unit.deps.iter().all(|d| detached_outs.contains(d));
        unit.detached = det;
        if det && !unit.out.is_empty() {
            detached_outs.insert(unit.out.clone());
        }
    }

    let detached_map: BTreeMap<String, Unit> = ordered
        .iter()
        .filter(|u| u.detached && !u.out.is_empty())
        .map(|u| (u.out.clone(), u.clone()))
        .collect();
    let det_units = order_units(detached_map)?;

    let mut reads_set = BTreeSet::new();
    for unit in ordered.iter() {
        for inp in &unit.inputs {
            if detached_outs.contains(&inp.output) {
                reads_set.insert((inp.output.clone(), inp.name.clone()));
            }
        }
    }

    let mut det_crate_paths = BTreeSet::new();
    let mut det_pre_paths = BTreeSet::new();
    for unit in &det_units {
        det_crate_paths.extend(unit.sources.iter().cloned());
        det_pre_paths.extend(unit.prebuilt.iter().cloned());
    }

    Ok(DetachedPlan {
        crates: det_crate_paths
            .into_iter()
            .filter_map(|p| crates.get(&p).cloned())
            .collect(),
        prebuilt: det_pre_paths
            .into_iter()
            .filter_map(|p| {
                prebuilt.get(&p).map(|arc| PrebuiltOutput {
                    archive: arc.clone(),
                    path: p,
                })
            })
            .collect(),
        reads: reads_set
            .into_iter()
            .map(|(output, name)| DetachedRead { name, output })
            .collect(),
        units: det_units,
    })
}

pub struct WaveSelection<'a> {
    pub waiting: BTreeMap<String, &'a ScriptRun>,
    pub ready: Vec<&'a ScriptRun>,
    pub selected: BTreeSet<String>,
    pub more: bool,
    pub pending_closure: BTreeSet<String>,
}

/// Partition waiting build scripts into the next ready wave.
/// When `external_only` is true, only workspace-independent external build scripts run;
/// once none remain, `more = true` returns settled external build-dependencies so workspace
/// waves never re-visit third-party units across workspace edits.
/// Returns `Ok(None)` when no build scripts remain unanswered.
pub fn select_wave<'a>(
    outputs: &BTreeMap<String, &CommandRecord>,
    runs: &'a [ScriptRun],
    external_only: bool,
    env_cfg: &PlanEnv,
) -> Result<Option<WaveSelection<'a>>, String> {
    for run in runs {
        if !outputs.contains_key(&run.compiled()) {
            return Err(format!(
                "unrecognized build script {}",
                run.command.program()
            ));
        }
    }

    let mut waiting: BTreeMap<String, &'a ScriptRun> = BTreeMap::new();
    for run in runs {
        if !run.answered(&env_cfg.answers) {
            waiting.insert(run.out()?.to_string(), run);
        }
    }
    if waiting.is_empty() {
        return Ok(None);
    }

    let final_set = holding(outputs, |cmd| {
        cmd.spec
            .env
            .get("OUT_DIR")
            .is_none_or(|o| !waiting.contains_key(o))
    })?;
    let settled = if external_only {
        let alone_set = holding(outputs, |cmd| cmd.external(&env_cfg.source))?;
        final_set.intersection(&alone_set).cloned().collect()
    } else {
        final_set
    };

    let mut ready: Vec<&'a ScriptRun> = Vec::new();
    for &run in waiting.values() {
        let run_out = run.out()?;
        let escalated = external_only
            && (!run.command.external(&env_cfg.source)
                || env_cfg.answers.join(format!("{}.workspace", run.key)).exists());
        if !escalated
            && settled.contains(&run.compiled())
            && script_deps_answered(run_out, outputs, &waiting)?
        {
            ready.push(run);
        }
    }

    if ready.is_empty() {
        if !external_only {
            return Err("no build script is ready to run".to_string());
        }
        let pending_closure = closure(waiting.values().map(|r| r.compiled()), outputs)?;
        let waiting_compiled: BTreeSet<String> = waiting.values().map(|r| r.compiled()).collect();
        let ext_deps: Vec<String> = pending_closure
            .intersection(&settled)
            .filter(|o| !waiting_compiled.contains(*o))
            .cloned()
            .collect();
        let selected = closure(ext_deps, outputs)?;
        return Ok(Some(WaveSelection {
            waiting,
            ready,
            selected,
            more: true,
            pending_closure,
        }));
    }

    let selected = closure(ready.iter().map(|r| r.compiled()), outputs)?;

    Ok(Some(WaveSelection {
        waiting,
        ready,
        selected,
        more: false,
        pending_closure: BTreeSet::new(),
    }))
}

fn script_deps_answered(
    run_out: &str,
    outputs: &BTreeMap<String, &CommandRecord>,
    waiting: &BTreeMap<String, &ScriptRun>,
) -> Result<bool, String> {
    for cmd in outputs.values() {
        if cmd.spec.env.get("OUT_DIR").map(String::as_str) != Some(run_out) {
            continue;
        }
        for dep in ancestors(cmd, outputs)? {
            if let Some(dep_cmd) = outputs.get(&dep) {
                if dep_cmd
                    .spec
                    .env
                    .get("OUT_DIR")
                    .is_some_and(|o| o != run_out && waiting.contains_key(o))
                {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}
