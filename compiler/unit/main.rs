mod json;
mod release_buckets;
mod runner;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{exit, Command, Stdio};

pub(crate) const PACKAGE_ENV_KEYS_VAR: &str = "DAGGER_RUST_PACKAGE_ENV_KEYS";
pub(crate) const TOOL_ENV_KEYS_VAR: &str = "DAGGER_RUST_TOOL_ENV_KEYS";
pub(crate) const TOOL_PATHS_VAR: &str = "DAGGER_RUST_TOOL_PATHS";
const NORMALIZE_CHUNK_SIZE: usize = 4 * 1024 * 1024;
const NORMALIZE_OVERLAP: usize = 256;
const SIGKILL: i32 = 9;

extern "C" {
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompileMode {
    Normal,
    MetaOnly,
    BucketLib,
    BucketBin,
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let result = if let Some(shim_res) = release_buckets::maybe_run_capture_shim(&args) {
        shim_res
    } else {
        match args.get(1).map(String::as_str) {
            Some("compile") => cmd_compile(CompileMode::Normal, &args[2..]),
            Some("compile-bucket-lib") => cmd_compile(CompileMode::BucketLib, &args[2..]),
            Some("compile-bucket-bin") => cmd_compile(CompileMode::BucketBin, &args[2..]),
            Some("meta" | "--meta") => cmd_compile(CompileMode::MetaOnly, &args[2..]),
            Some("run") => cmd_run(&args[2..]),
            Some("script-run") => cmd_script_run(&args[2..]),
            Some("links") => cmd_links(),
            Some("bucket-compile") => release_buckets::cmd_bucket_compile(&args[2..]),
            Some("bucket-pack") => release_buckets::cmd_bucket_pack(&args[2..]),
            Some("bucket-link") => release_buckets::cmd_bucket_link(&args[2..]),
            _ => cmd_compile(CompileMode::Normal, &args[1..]),
        }
    };
    match result {
        Ok(code) => exit(code),
        Err(err) => {
            eprintln!("unit: {err}");
            exit(1);
        }
    }
}

pub(crate) fn mkdir_all(path: impl AsRef<Path>) -> Result<(), String> {
    let p = path.as_ref();
    fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))
}

pub(crate) fn write_file(path: impl AsRef<Path>, bytes: &[u8]) -> Result<(), String> {
    let p = path.as_ref();
    fs::write(p, bytes).map_err(|e| format!("write {}: {e}", p.display()))
}

fn any_dep_outside(deps: &[String]) -> bool {
    deps.iter().any(|dep| Path::new(dep).join(".outside").exists())
}

fn load_action_spec(script: &str, apply_pkg_env: bool) -> Result<json::ActionSpec, String> {
    let mut spec = json::ActionSpec::read(Path::new(script))?;
    if apply_pkg_env {
        for var in [PACKAGE_ENV_KEYS_VAR, TOOL_ENV_KEYS_VAR] {
            let keys = env::var(var).ok();
            apply_package_env_overrides(&mut spec.env, keys.as_deref(), |k| env::var(k).ok());
            spec.env.remove(var);
        }
    }
    let tool_paths = env::var(TOOL_PATHS_VAR).ok();
    let fallback_path = env::var("PATH").ok();
    prepend_tool_paths(&mut spec.env, tool_paths.as_deref(), fallback_path.as_deref());
    spec.env.remove(TOOL_PATHS_VAR);
    Ok(spec)
}

fn cmd_compile(mode: CompileMode, args: &[String]) -> Result<i32, String> {
    if args.len() < 6 {
        eprintln!("usage: unit compile|compile-bucket-lib|compile-bucket-bin|meta <script> <out> <tolerate> <listed> <own> <state> [deps...]");
        return Ok(2);
    }
    let meta_only = mode == CompileMode::MetaOnly;
    let script = &args[0];
    let out = &args[1];
    let tolerate = args[2] == "1";
    let listed = args[3] == "1";
    let own = &args[4];
    let state = &args[5];
    let deps = &args[6..];

    let id = unit_id_from_script(script, "unit");
    let status_path = format!("/res/{id}.status");

    mkdir_all("/res")?;
    mkdir_all(out)?;

    if any_dep_outside(deps) {
        write_file(Path::new(out).join(".outside"), b"")?;
        write_file(&status_path, b"")?;
        return Ok(0);
    }

    unpack_view_tar()?;
    install_reads_symlinks(script)?;

    let spec = load_action_spec(script, true)?;
    let stateless_incr = spec.argv.iter().any(|a| {
        a == release_buckets::STATELESS_INCR_ARG || a == release_buckets::STATELESS_INCR_FLAG
    });
    if stateless_incr {
        let _ = fs::remove_dir_all(release_buckets::STATELESS_INCR_DIR);
        mkdir_all(release_buckets::STATELESS_INCR_DIR)?;
    }
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .env_remove(PACKAGE_ENV_KEYS_VAR)
        .env_remove(TOOL_ENV_KEYS_VAR)
        .env_remove(TOOL_PATHS_VAR);
    if mode == CompileMode::BucketBin {
        release_buckets::setup_capture_shims()?;
        cmd.env(release_buckets::CAPTURE_DIR_VAR, format!("{out}/bucket-capture"))
            .env(release_buckets::CAPTURE_LD_DIR_VAR, release_buckets::CAPTURE_LD_DIR)
            .env(release_buckets::UNIT_OUT_VAR, out);
    }
    if !meta_only && state != "-" {
        cmd.arg("-C").arg(format!("incremental={state}"));
    }

    let (code, stderr_bytes) = if meta_only {
        run_quit_on_rmeta(&mut cmd, Path::new(out))?
    } else {
        let output = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("spawn {}: {e}", spec.argv[0]))?;
        (output.status.code().unwrap_or(1), output.stderr)
    };

    if stateless_incr {
        let _ = fs::remove_dir_all(release_buckets::STATELESS_INCR_DIR);
    }

    let mut buckets_inlined = false;
    if code == 0 {
        match mode {
            CompileMode::BucketLib => {
                buckets_inlined = release_buckets::finalize_bucket_lib(Path::new(out), &spec.argv)?;
            }
            CompileMode::BucketBin => {
                release_buckets::finalize_bucket_bin(Path::new(out), &spec.argv, &spec.cwd)?;
            }
            CompileMode::Normal if state != "-" => normalize_rlibs_in(Path::new(out))?,
            _ => {}
        }
    }

    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    if code != 0 && tolerate {
        let outside = detect_outside_reads(&stderr_str, own, listed);
        if !outside.is_empty() {
            let mut body = String::new();
            for line in outside {
                body.push_str(&line);
                body.push('\n');
            }
            write_file(&status_path, body.as_bytes())?;
            write_file(Path::new(out).join(".outside"), b"")?;
            return Ok(0);
        }
    }

    let is_workspace = Path::new(own).starts_with("/src");
    let (rendered_log, warnings) = render_rustc_stderr(&stderr_str, is_workspace);

    write_file("/res/log", rendered_log.as_bytes())?;
    if !rendered_log.is_empty() && (!meta_only || code != 0) {
        let _ = io::stderr().write_all(rendered_log.as_bytes());
    }
    if is_workspace {
        let body = if buckets_inlined {
            format!("warnings={warnings}\nbuckets=inline\n")
        } else {
            format!("warnings={warnings}\n")
        };
        write_file(&status_path, body.as_bytes())?;
    } else {
        write_file(&status_path, b"")?;
    }
    Ok(code)
}

fn install_reads_symlinks(script: &str) -> Result<(), String> {
    install_reads_symlinks_path(Path::new(&format!("{script}.reads")))
}

pub(crate) fn install_reads_symlinks_path(path: &Path) -> Result<(), String> {
    let Ok(reads) = fs::read_to_string(path) else {
        return Ok(());
    };
    for line in reads.lines() {
        let Some((at, name)) = line.split_once('\t') else {
            continue;
        };
        if let Some(parent) = Path::new(at).parent() {
            mkdir_all(parent)?;
        }
        let target = format!("/reads/{name}");
        if let Err(err) = symlink(&target, at) {
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(format!("symlink {at} -> {target}: {err}"));
            }
        }
    }
    Ok(())
}

fn detect_outside_reads(stderr: &str, own: &str, listed: bool) -> BTreeSet<String> {
    let own_rel = own.strip_prefix("/src").unwrap_or(own);
    let mut outside = collect_missing_from_stderr(stderr, own_rel);
    if outside.is_empty() {
        outside = collect_broken_symlinks(Path::new(own), own_rel);
    }
    if outside.is_empty() && listed {
        let manifest = format!("{own_rel}/Cargo.toml");
        let manifest = manifest.strip_prefix('/').unwrap_or(&manifest);
        outside.insert(format!("{own_rel}\t{manifest}"));
    }
    outside
}

fn render_rustc_stderr(stderr: &str, is_workspace: bool) -> (String, usize) {
    let mut rendered_log = String::new();
    let mut warnings: usize = 0;
    for line in stderr.lines() {
        match json::parse_rustc_message(line) {
            Some(json::RustcMessage::Diagnostic { level, rendered }) => {
                if is_workspace && level == "warning" {
                    warnings += 1;
                }
                if let Some(text) = rendered {
                    rendered_log.push_str(&text);
                }
            }
            Some(json::RustcMessage::Artifact { .. } | json::RustcMessage::Other) => {}
            None => {
                rendered_log.push_str(line);
                rendered_log.push('\n');
            }
        }
    }
    (rendered_log, warnings)
}

fn run_quit_on_rmeta(cmd: &mut Command, out_dir: &Path) -> Result<(i32, Vec<u8>), String> {
    cmd.stdout(Stdio::inherit()).stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn rustc: {e}"))?;
    let pid = child.id() as i32;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "missing piped stderr".to_string())?;
    let mut reader = BufReader::new(stderr);
    let mut captured = Vec::new();
    let mut line_buf = Vec::new();
    let mut got_rmeta = false;

    loop {
        line_buf.clear();
        match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                captured.extend_from_slice(&line_buf);
                if let Ok(line) = std::str::from_utf8(&line_buf) {
                    if matches!(
                        json::parse_rustc_message(line),
                        Some(json::RustcMessage::Artifact { ref emit }) if emit == "metadata"
                    ) {
                        got_rmeta = true;
                        // Kill the process group before reaping `child` so `pid` cannot be reused.
                        unsafe {
                            kill(-pid, SIGKILL);
                        }
                        break;
                    }
                }
            }
        }
    }

    let status = child.wait().map_err(|e| format!("wait rustc: {e}"))?;
    if got_rmeta {
        if let Ok(entries) = fs::read_dir(out_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                }
            }
        }
        return Ok((0, Vec::new()));
    }
    Ok((status.code().unwrap_or(1), captured))
}

fn apply_package_env_overrides<F>(
    spec_env: &mut BTreeMap<String, String>,
    keys_csv: Option<&str>,
    lookup: F,
) where
    F: Fn(&str) -> Option<String>,
{
    let Some(keys) = keys_csv else {
        return;
    };
    for key in keys.split(',').filter(|k| !k.is_empty()) {
        if let Some(val) = lookup(key) {
            spec_env.insert(key.to_string(), val);
        }
    }
}

fn prepend_tool_paths(
    spec_env: &mut BTreeMap<String, String>,
    tool_paths: Option<&str>,
    fallback_path: Option<&str>,
) {
    let Some(prefix) = tool_paths.filter(|s| !s.is_empty()) else {
        return;
    };
    let existing = spec_env
        .get("PATH")
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .or_else(|| fallback_path.filter(|p| !p.is_empty()));
    let next = match existing {
        Some(base) if base == prefix || base.starts_with(&format!("{prefix}:")) => base.to_string(),
        Some(base) => format!("{prefix}:{base}"),
        None => prefix.to_string(),
    };
    spec_env.insert("PATH".to_string(), next);
}

fn normalize_rlibs_in(out_dir: &Path) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(out_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("rlib") && p.is_file() {
            normalize_rlib(&p).map_err(|e| format!("normalize {}: {e}", p.display()))?;
        }
    }
    Ok(())
}

// `rustc -C incremental` stamps random `.([a-z0-9]+).rcgu.o` session tokens into
// `.rlib` ar member headers, GNU `//` long-filename tables, and `lib.rmeta*`
// members. Seek past `.rcgu.o` object payloads and stream `lib.rmeta` in
// overlapped chunks so arbitrarily large archives normalize deterministically
// in O(metadata) time and constant RAM.
fn normalize_rlib(path: &Path) -> io::Result<()> {
    normalize_rlib_with_chunk(path, NORMALIZE_CHUNK_SIZE, NORMALIZE_OVERLAP)
}

fn normalize_rlib_with_chunk(path: &Path, chunk_size: usize, overlap: usize) -> io::Result<()> {
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;
    let mut magic = [0u8; 8];
    if f.read_exact(&mut magic).is_err() || &magic != b"!<arch>\n" {
        return Ok(());
    }
    let file_len = f.metadata()?.len();
    let mut pos: u64 = 8;
    let mut hdr = [0u8; 60];
    while pos + 60 <= file_len {
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut hdr)?;
        if &hdr[58..60] != b"`\n" {
            break;
        }
        let Ok(size) = std::str::from_utf8(&hdr[48..58])
            .unwrap_or("")
            .trim()
            .parse::<u64>()
        else {
            break;
        };
        let Some(member_start) = pos.checked_add(60) else {
            break;
        };
        let Some(member_end) = member_start.checked_add(size).filter(|&e| e <= file_len) else {
            break;
        };

        let mut name_buf = [0u8; 16];
        name_buf.copy_from_slice(&hdr[0..16]);
        if zero_rcgu_tokens(&mut name_buf) {
            f.seek(SeekFrom::Start(pos))?;
            f.write_all(&name_buf)?;
        }

        let name = std::str::from_utf8(&hdr[0..16]).unwrap_or("").trim();
        if (name == "//" || name.starts_with("lib.rmeta")) && size > 0 {
            normalize_member_range(&mut f, member_start, size, chunk_size, overlap)?;
        }

        let Some(next) = member_end.checked_add(size & 1) else {
            break;
        };
        pos = next;
    }
    Ok(())
}

fn normalize_member_range(
    f: &mut fs::File,
    member_start: u64,
    size: u64,
    chunk_size: usize,
    overlap: usize,
) -> io::Result<()> {
    let chunk = chunk_size.max(overlap + 1);
    let buf_len = usize::try_from(size).map_or(chunk, |s| s.min(chunk));
    let mut buf = vec![0u8; buf_len];
    let mut offset: u64 = 0;
    while offset < size {
        let len = usize::try_from(size - offset).map_or(buf.len(), |r| r.min(buf.len()));
        f.seek(SeekFrom::Start(member_start + offset))?;
        f.read_exact(&mut buf[..len])?;
        if zero_rcgu_tokens(&mut buf[..len]) {
            f.seek(SeekFrom::Start(member_start + offset))?;
            f.write_all(&buf[..len])?;
        }
        if offset + (len as u64) >= size {
            break;
        }
        offset += (len - overlap) as u64;
    }
    Ok(())
}

fn zero_rcgu_tokens(buf: &mut [u8]) -> bool {
    const SUFFIX: &[u8] = b".rcgu.o";
    let mut changed = false;
    let mut i = 0;
    while i + SUFFIX.len() <= buf.len() {
        if &buf[i..i + SUFFIX.len()] == SUFFIX {
            let mut start = i;
            while start > 0 && (buf[start - 1].is_ascii_lowercase() || buf[start - 1].is_ascii_digit()) {
                start -= 1;
            }
            if start < i && start > 0 && buf[start - 1] == b'.' {
                for b in &mut buf[start..i] {
                    if *b != b'0' {
                        *b = b'0';
                        changed = true;
                    }
                }
            }
            i += SUFFIX.len();
        } else {
            i += 1;
        }
    }
    changed
}

fn push_missing_src_rel(out: &mut BTreeSet<String>, own_rel: &str, abs: &Path) {
    if let Some(rel) = abs.to_str().and_then(|s| s.strip_prefix("/src/")) {
        if !rel.is_empty() && !abs.exists() {
            out.insert(format!("{own_rel}\t{rel}"));
        }
    }
}

fn collect_missing_from_stderr(stderr: &str, own_rel: &str) -> BTreeSet<String> {
    const PATTERNS: &[(&str, char, &str)] = &[
        ("couldn't read `", '`', ""),
        ("couldn't find file `", '`', ""),
        ("couldn\u{2019}t read `", '`', ""),
        ("couldn\u{2019}t find file `", '`', ""),
        ("folder '", '\'', " does not exist"),
    ];
    let mut out = BTreeSet::new();
    for &(needle, close, suffix) in PATTERNS {
        let mut rest = stderr;
        while let Some(idx) = rest.find(needle) {
            let after = &rest[idx + needle.len()..];
            let Some(end) = after.find(close) else {
                break;
            };
            let raw = &after[..end];
            let trailing = &after[end + close.len_utf8()..];
            if suffix.is_empty() || trailing.starts_with(suffix) {
                let abs = lexical_abs(Path::new("/src"), Path::new(raw));
                push_missing_src_rel(&mut out, own_rel, &abs);
            }
            rest = trailing;
        }
    }
    out
}

fn visit_symlinks(root: &Path, mut on_symlink: impl FnMut(&Path)) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                on_symlink(&p);
            } else if ft.is_dir() {
                stack.push(p);
            }
        }
    }
}

fn collect_broken_symlinks(root: &Path, own_rel: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    visit_symlinks(root, |p| {
        if p.exists() {
            return;
        }
        if let Ok(target) = fs::read_link(p) {
            let base = p.parent().unwrap_or(Path::new("/src"));
            let abs = lexical_abs(base, &target);
            push_missing_src_rel(&mut out, own_rel, &abs);
        }
    });
    out
}

fn lexical_abs(base: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut stack: Vec<OsString> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::RootDir => stack.clear(),
            Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(s) => stack.push(s.to_os_string()),
        }
    }
    let mut res = PathBuf::from("/");
    for s in stack {
        res.push(s);
    }
    res
}

fn unit_id_from_script<'a>(script: &'a str, fallback: &'a str) -> &'a str {
    let file_name = Path::new(script)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback);
    file_name
        .strip_suffix(".json")
        .or_else(|| file_name.strip_suffix(".sh"))
        .unwrap_or(file_name)
}

pub(crate) fn unpack_view_tar() -> Result<(), String> {
    if !Path::new("/view/inputs.tar").is_file() {
        return Ok(());
    }
    let status = Command::new("tar")
        .args(["-xf", "/view/inputs.tar", "-C", "/"])
        .status()
        .map_err(|e| format!("unpack /view/inputs.tar: {e}"))?;
    if !status.success() {
        return Err(format!("unpack /view/inputs.tar exited with {status}"));
    }
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<i32, String> {
    if args.len() < 3 {
        eprintln!("usage: unit run <package> <script> <cargo-tmpdir> [deps...]");
        return Ok(2);
    }
    let script = &args[1];
    let temporary = &args[2];
    let deps = &args[3..];

    mkdir_all("/res")?;
    let id = unit_id_from_script(script, "test");
    let outcome = format!("/res/{id}.test");

    if any_dep_outside(deps) {
        write_file(&outcome, b"")?;
        return Ok(0);
    }

    unpack_view_tar()?;
    if !temporary.is_empty() {
        mkdir_all(temporary)?;
    }

    let spec = load_action_spec(script, true)?;
    let cfg = runner::RunConfig::from_env();
    let code = runner::run_test_spec(&spec, &cfg);
    if code == 0 {
        write_file(&outcome, b"")?;
    } else {
        write_file(&outcome, format!("{code}\n").as_bytes())?;
    }
    Ok(code)
}

fn cmd_script_run(args: &[String]) -> Result<i32, String> {
    if args.len() < 3 {
        eprintln!("usage: unit script-run <script> <out> <package-dir>");
        return Ok(2);
    }
    let script = &args[0];
    let out = &args[1];
    let directory = &args[2];

    mkdir_all("/res")?;
    mkdir_all(out)?;
    unpack_view_tar()?;

    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .to_string();
    let spec = load_action_spec(script, true)?;
    let output = Command::new(&spec.argv[0])
        .args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .env_remove(PACKAGE_ENV_KEYS_VAR)
        .env_remove(TOOL_ENV_KEYS_VAR)
        .env_remove(TOOL_PATHS_VAR)
        .env("NUM_JOBS", &jobs)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("spawn build script {}: {e}", spec.argv[0]))?;
    write_file("/res/stdout", &output.stdout)?;

    let mut status_str = output.status.code().unwrap_or(1).to_string();
    if status_str == "0" {
        let base = Path::new(directory);
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let watched = line
                .strip_prefix("cargo::rerun-if-changed=")
                .or_else(|| line.strip_prefix("cargo:rerun-if-changed="));
            if let Some(w) = watched {
                if realpath_m(base, Path::new(w)).starts_with("/src") {
                    status_str = "workspace".to_string();
                    break;
                }
            }
        }
    }
    if status_str == "0" {
        let rel_out = out.trim_start_matches('/');
        let st = Command::new("tar")
            .args([
                "--sort=name",
                "--mtime=@0",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "-cf",
                "/res/out.tar",
                "-C",
                "/",
                rel_out,
            ])
            .status()
            .map_err(|e| format!("archive {out}: {e}"))?;
        if !st.success() {
            return Err(format!("tar {out} exited with {st}"));
        }
    }
    write_file("/res/status", format!("{status_str}\n").as_bytes())?;
    Ok(0)
}

fn cmd_links() -> Result<i32, String> {
    let root = Path::new("/src");
    let mut results = BTreeSet::new();
    visit_symlinks(root, |p| {
        let linked = realpath_m(root, p);
        if let (Ok(rel), Ok(target)) = (p.strip_prefix(root), linked.strip_prefix(root)) {
            if let (Some(r), Some(t)) = (rel.to_str(), target.to_str()) {
                results.insert(format!("{r}\t{t}"));
            }
        }
    });
    let mut out = io::stdout().lock();
    for line in results {
        let _ = writeln!(out, "{line}");
    }
    Ok(0)
}

fn join_reversed(mut base: PathBuf, suffix: Vec<OsString>) -> PathBuf {
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    lexical_abs(Path::new("/"), &base)
}

fn realpath_m(base: &Path, path: &Path) -> PathBuf {
    let mut cur = lexical_abs(base, path);
    for _ in 0..40 {
        if let Ok(canon) = fs::canonicalize(&cur) {
            return canon;
        }
        let mut suffix: Vec<OsString> = Vec::new();
        let mut probe = cur.clone();
        let mut expanded = false;
        while let Some(name) = probe.file_name().map(OsString::from) {
            if let Ok(meta) = fs::symlink_metadata(&probe) {
                if meta.file_type().is_symlink() {
                    if let Ok(target) = fs::read_link(&probe) {
                        let parent = probe.parent().unwrap_or(Path::new("/"));
                        cur = join_reversed(lexical_abs(parent, &target), suffix);
                        expanded = true;
                        break;
                    }
                } else if let Ok(canon) = fs::canonicalize(&probe) {
                    return join_reversed(canon, suffix);
                }
            }
            suffix.push(name);
            if !probe.pop() {
                break;
            }
        }
        if !expanded {
            return cur;
        }
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_ar_member(out: &mut Vec<u8>, name: &str, body: &[u8]) {
        let mut hdr = [b' '; 60];
        let name_bytes = name.as_bytes();
        let copy_len = name_bytes.len().min(16);
        hdr[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        let size_str = body.len().to_string();
        hdr[48..48 + size_str.len()].copy_from_slice(size_str.as_bytes());
        hdr[58] = b'`';
        hdr[59] = b'\n';
        out.extend_from_slice(&hdr);
        out.extend_from_slice(body);
        if body.len() & 1 == 1 {
            out.push(b'\n');
        }
    }

    #[test]
    fn collect_missing_handles_rust_embed_panic() {
        let stderr = r#"{"$message_type":"diagnostic","message":"proc-macro derive panicked","children":[{"message":"message: #[derive(RustEmbed)] folder '/src/crates/assets/../../assets' does not exist. cwd: '/src'"}],"rendered":"= help: message: #[derive(RustEmbed)] folder '/src/crates/assets/../../assets/' does not exist. cwd: '/src'\n"}"#;
        let got = collect_missing_from_stderr(stderr, "crates/assets");
        assert_eq!(got, BTreeSet::from(["crates/assets\tassets".to_string()]));
    }

    #[test]
    fn collect_missing_ignores_non_missing_folder_quote() {
        let stderr = "note: folder '/src/crates/assets/../../assets' is ignored\n";
        assert!(collect_missing_from_stderr(stderr, "crates/assets").is_empty());
    }

    #[test]
    fn collect_missing_handles_include_and_rust_embed_together() {
        let stderr = "error: couldn't read `/src/crates/app/../../NOTE.txt`: No such file\n\
                      #[derive(RustEmbed)] folder '/src/crates/app/../../assets' does not exist\n";
        let got = collect_missing_from_stderr(stderr, "crates/app");
        assert_eq!(
            got,
            BTreeSet::from([
                "crates/app\tNOTE.txt".to_string(),
                "crates/app\tassets".to_string(),
            ])
        );
    }

    #[test]
    fn normalize_rlib_streams_across_chunk_boundaries_and_skips_objects() {
        let mut archive = b"!<arch>\n".to_vec();
        write_ar_member(&mut archive, "//", b"foo.ab12cd34ef56.rcgu.o/\n");
        let mut rmeta = vec![b'X'; 56];
        rmeta.extend_from_slice(b"crate.9z8y7x6w5v4u.rcgu.o");
        rmeta.extend_from_slice(&[b'Y'; 64]);
        rmeta.extend_from_slice(b"tail.1a2b3c4d.rcgu.o");
        write_ar_member(&mut archive, "lib.rmeta", &rmeta);
        write_ar_member(&mut archive, "a.1234abcd.rcgu.o", b"keep.deadbeef1234.rcgu.o");

        let tmp = env::temp_dir().join(format!("dagger-unit-norm-chunk-{}.rlib", std::process::id()));
        fs::write(&tmp, &archive).unwrap();
        normalize_rlib_with_chunk(&tmp, 64, 32).unwrap();
        let after = fs::read(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);

        let text = String::from_utf8_lossy(&after);
        assert!(text.contains("foo.000000000000.rcgu.o/"));
        assert!(text.contains("crate.000000000000.rcgu.o"));
        assert!(text.contains("tail.00000000.rcgu.o"));
        assert!(text.contains("keep.deadbeef1234.rcgu.o"));
    }

    #[test]
    fn unit_id_from_script_strips_known_suffixes() {
        assert_eq!(unit_id_from_script("/plan/u001.json", "unit"), "u001");
        assert_eq!(unit_id_from_script("/plan/t042.sh", "test"), "t042");
        assert_eq!(unit_id_from_script("/plan/raw", "unit"), "raw");
        assert_eq!(unit_id_from_script("/", "fallback"), "fallback");
    }

    #[test]
    fn package_env_overrides_stale_spec_env() {
        let mut spec_env = BTreeMap::from([
            ("PATH".to_string(), "/usr/bin:/t/deps".to_string()),
            ("BASE_TAG".to_string(), "stale-plan-time".to_string()),
            ("KEEP_ME".to_string(), "from-cargo".to_string()),
        ]);
        let container_env = BTreeMap::from([
            ("BASE_TAG".to_string(), "fresh-override".to_string()),
            ("NEW_VAR".to_string(), "added-val".to_string()),
        ]);
        apply_package_env_overrides(&mut spec_env, Some("BASE_TAG,NEW_VAR"), |k| {
            container_env.get(k).cloned()
        });
        assert_eq!(spec_env.get("BASE_TAG").map(String::as_str), Some("fresh-override"));
        assert_eq!(spec_env.get("NEW_VAR").map(String::as_str), Some("added-val"));
        assert_eq!(spec_env.get("PATH").map(String::as_str), Some("/usr/bin:/t/deps"));
        assert_eq!(spec_env.get("KEEP_ME").map(String::as_str), Some("from-cargo"));
        prepend_tool_paths(&mut spec_env, Some("/tools/protoc/bin"), Some("/usr/bin"));
        assert_eq!(
            spec_env.get("PATH").map(String::as_str),
            Some("/tools/protoc/bin:/usr/bin:/t/deps")
        );
        // When spec.env lacks PATH, fall back to container PATH so /usr/bin is preserved.
        let mut no_path = BTreeMap::new();
        prepend_tool_paths(&mut no_path, Some("/tools/protoc/bin"), Some("/usr/bin:/bin"));
        assert_eq!(
            no_path.get("PATH").map(String::as_str),
            Some("/tools/protoc/bin:/usr/bin:/bin")
        );
    }
}
