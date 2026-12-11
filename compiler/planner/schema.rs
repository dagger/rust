//! Strongly-typed JSON wire schemas for `plan.json`, `detached.json`, and `wave.json`.

use std::path::Path;

use crate::json::JsonWriter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    Lib,
    Test,
    Doctest,
}

impl UnitKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UnitKind::Lib => "lib",
            UnitKind::Test => "test",
            UnitKind::Doctest => "doctest",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactFile {
    pub name: String,
    pub path: String,
}

impl ArtifactFile {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("name", &self.name);
            o.field_str("path", &self.path);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactInput {
    pub name: String,
    pub output: String,
    pub path: String,
}

impl ArtifactInput {
    pub fn new(output: &str, name: &str, path: Option<&str>) -> Self {
        let full = match path {
            Some(p) => p.to_string(),
            None => Path::new(output)
                .join(name)
                .to_string_lossy()
                .into_owned(),
        };
        Self {
            name: name.to_string(),
            output: output.to_string(),
            path: full,
        }
    }

    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("name", &self.name);
            o.field_str("output", &self.output);
            o.field_str("path", &self.path);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedRead {
    pub name: String,
    pub output: String,
}

impl DetachedRead {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("name", &self.name);
            o.field_str("output", &self.output);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateRef {
    pub checksum: String,
    pub name: String,
    pub path: String,
    pub version: String,
}

impl CrateRef {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("checksum", &self.checksum);
            o.field_str("name", &self.name);
            o.field_str("path", &self.path);
            o.field_str("version", &self.version);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrebuiltOutput {
    pub archive: String,
    pub path: String,
}

impl PrebuiltOutput {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("archive", &self.archive);
            o.field_str("path", &self.path);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptJob {
    pub command: String,
    pub dir: String,
    pub key: String,
    pub name: String,
    pub out: String,
    pub prebuilt: Vec<String>,
    pub program: ArtifactInput,
    pub sources: Vec<String>,
    pub view: String,
}

impl ScriptJob {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("command", &self.command);
            o.field_str("dir", &self.dir);
            o.field_str("key", &self.key);
            o.field_str("name", &self.name);
            o.field_str("out", &self.out);
            o.field_str_array("prebuilt", &self.prebuilt);
            o.field_with("program", |w| self.program.write_json(w));
            o.field_str_array("sources", &self.sources);
            o.field_str("view", &self.view);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedUnit {
    pub name: String,
    pub out: String,
    pub recorded: String,
}

impl ServedUnit {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_str("name", &self.name);
            o.field_str("out", &self.out);
            o.field_str("recorded", &self.recorded);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub clippy: bool,
    pub command: String,
    pub command_hash: String,
    pub deps: Vec<String>,
    pub detached: bool,
    pub dir: String,
    pub executable: String,
    pub external: bool,
    pub files: Vec<String>,
    pub finals: Vec<ArtifactFile>,
    pub helpers: Vec<ArtifactInput>,
    pub inputs: Vec<ArtifactInput>,
    pub kind: UnitKind,
    pub lto: bool,
    pub name: String,
    pub opt_level: String,
    pub out: String,
    pub package: String,
    pub prebuilt: Vec<String>,
    pub recorded: String,
    pub root: String,
    pub runner: String,
    pub runtime: Vec<ArtifactInput>,
    pub runtime_prebuilt: Vec<String>,
    pub runtime_tmp: String,
    pub runtime_view: String,
    pub script: String,
    pub sources: Vec<String>,
    pub view: String,
}

impl Unit {
    pub fn write_json(&self, w: &mut JsonWriter) {
        w.write_object(|o| {
            o.field_bool("clippy", self.clippy);
            o.field_str("command", &self.command);
            o.field_str("commandHash", &self.command_hash);
            o.field_str_array("deps", &self.deps);
            o.field_bool("detached", self.detached);
            o.field_str("dir", &self.dir);
            o.field_str("executable", &self.executable);
            o.field_bool("external", self.external);
            o.field_str_array("files", &self.files);
            o.field_array("finals", &self.finals, |w, f| f.write_json(w));
            o.field_array("helpers", &self.helpers, |w, a| a.write_json(w));
            o.field_array("inputs", &self.inputs, |w, a| a.write_json(w));
            o.field_str("kind", self.kind.as_str());
            o.field_bool("lto", self.lto);
            o.field_str("name", &self.name);
            o.field_str("optLevel", &self.opt_level);
            o.field_str("out", &self.out);
            o.field_str("package", &self.package);
            o.field_str_array("prebuilt", &self.prebuilt);
            o.field_str("recorded", &self.recorded);
            o.field_str("root", &self.root);
            o.field_str("runner", &self.runner);
            o.field_array("runtime", &self.runtime, |w, a| a.write_json(w));
            o.field_str_array("runtimePrebuilt", &self.runtime_prebuilt);
            o.field_str("runtimeTmp", &self.runtime_tmp);
            o.field_str("runtimeView", &self.runtime_view);
            o.field_str("script", &self.script);
            o.field_str_array("sources", &self.sources);
            o.field_str("view", &self.view);
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub crates: Vec<CrateRef>,
    pub prebuilt: Vec<PrebuiltOutput>,
    pub supported: bool,
    pub units: Vec<Unit>,
}

impl Plan {
    pub fn unsupported() -> Self {
        Self {
            crates: Vec::new(),
            prebuilt: Vec::new(),
            supported: false,
            units: Vec::new(),
        }
    }

    pub fn to_json_string(&self) -> String {
        let mut w = JsonWriter::new();
        w.write_object(|o| {
            o.field_array("crates", &self.crates, |w, c| c.write_json(w));
            o.field_array("prebuilt", &self.prebuilt, |w, p| p.write_json(w));
            o.field_bool("supported", self.supported);
            o.field_array("units", &self.units, |w, u| u.write_json(w));
        });
        w.into_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedPlan {
    pub crates: Vec<CrateRef>,
    pub prebuilt: Vec<PrebuiltOutput>,
    pub reads: Vec<DetachedRead>,
    pub units: Vec<Unit>,
}

impl DetachedPlan {
    pub fn to_json_string(&self) -> String {
        let mut w = JsonWriter::new();
        w.write_object(|o| {
            o.field_array("crates", &self.crates, |w, c| c.write_json(w));
            o.field_array("prebuilt", &self.prebuilt, |w, p| p.write_json(w));
            o.field_array("reads", &self.reads, |w, r| r.write_json(w));
            o.field_array("units", &self.units, |w, u| u.write_json(w));
        });
        w.into_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavePlan {
    pub crates: Vec<CrateRef>,
    pub prebuilt: Vec<PrebuiltOutput>,
    pub scripts: Vec<ScriptJob>,
    pub serve: Vec<ServedUnit>,
    pub supported: bool,
    pub units: Vec<Unit>,
}

impl WavePlan {
    pub fn empty(supported: bool) -> Self {
        Self {
            crates: Vec::new(),
            prebuilt: Vec::new(),
            scripts: Vec::new(),
            serve: Vec::new(),
            supported,
            units: Vec::new(),
        }
    }

    pub fn to_json_string(&self) -> String {
        let mut w = JsonWriter::new();
        w.write_object(|o| {
            o.field_array("crates", &self.crates, |w, c| c.write_json(w));
            o.field_array("prebuilt", &self.prebuilt, |w, p| p.write_json(w));
            o.field_array("scripts", &self.scripts, |w, s| s.write_json(w));
            o.field_array("serve", &self.serve, |w, s| s.write_json(w));
            o.field_bool("supported", self.supported);
            o.field_array("units", &self.units, |w, u| u.write_json(w));
        });
        w.into_string()
    }
}
