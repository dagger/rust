//! Runtime helper binary for compiled crate units, tests, build scripts, and
//! workspace symlink discovery:
//!   unit compile    <script> <out> <tolerate> <listed> <own> <state> [deps...]
//!   unit meta       <script> <out> <tolerate> <listed> <own> <state> [deps...]
//!   unit run        <package> <script> <cargo-tmpdir> [deps...]
//!   unit script-run <script> <out> <package-dir>
//!   unit links
//!
//! Compiled once per toolchain with zero third-party crates so crate steps
//! mount a single binary (/w/unit) with no bash/python3/perl/sed/grep shims.

mod json;
mod runner;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{exit, Command, Stdio};

const PACKAGE_ENV_KEYS_VAR: &str = "DAGGER_RUST_PACKAGE_ENV_KEYS";
const NORMALIZE_CHUNK_SIZE: usize = 4 * 1024 * 1024;
const NORMALIZE_OVERLAP: usize = 256;
const SIGKILL: i32 = 9;

extern "C" {
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn main() {
    let raw_args: Vec<String> = env::args().collect();
    match raw_args.get(1).map(|s| s.as_str()) {
        Some("compile") => cmd_compile(false, &raw_args[2..]),
        Some("meta") | Some("--meta") => cmd_compile(true, &raw_args[2..]),
        Some("run") => cmd_run(&raw_args[2..]),
        Some("script-run") => cmd_script_run(&raw_args[2..]),
        Some("links") => cmd_links(),
        _ => cmd_compile(false, &raw_args[1..]),
    }
}

fn cmd_compile(meta_only: bool, args: &[String]) {
    if args.len() < 6 {
        eprintln!("usage: unit compile|meta <script> <out> <tolerate> <listed> <own> <state> [deps...]");
        exit(2);
    }
    let script = &args[0];
    let out = &args[1];
    let tolerate = args[2] == "1";
    let listed = args[3] == "1";
    let own = &args[4];
    let state = &args[5];
    let deps = &args[6..];

    let id = unit_id_from_script(script, "unit");
    let status_path = format!("/res/{id}.status");

    fs::create_dir_all("/res").expect("mkdir /res");
    fs::create_dir_all(out).expect("mkdir out");

    if deps.iter().any(|dep| Path::new(dep).join(".outside").exists()) {
        fs::write(Path::new(out).join(".outside"), b"").expect("write .outside");
        fs::write(&status_path, b"").expect("write status");
        exit(0);
    }

    unpack_view_tar();

    let reads_path = format!("{script}.reads");
    if let Ok(reads) = fs::read_to_string(&reads_path) {
        for line in reads.lines() {
            if let Some((at, name)) = line.split_once('\t') {
                if let Some(parent) = Path::new(at).parent() {
                    fs::create_dir_all(parent).expect("mkdir read parent");
                }
                let target = format!("/reads/{name}");
                if let Err(err) = symlink(&target, at) {
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        eprintln!("symlink {at} -> {target}: {err}");
                        exit(1);
                    }
                }
            }
        }
    }

    let mut spec = json::ActionSpec::read(Path::new(script)).unwrap_or_else(|e| {
        eprintln!("unit compile: {e}");
        exit(1);
    });
    let pkg_env_keys = env::var(PACKAGE_ENV_KEYS_VAR).ok();
    apply_package_env_overrides(&mut spec.env, pkg_env_keys.as_deref(), |k| env::var(k).ok());
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .env_remove(PACKAGE_ENV_KEYS_VAR);
    if !meta_only && state != "-" {
        cmd.arg("-C").arg(format!("incremental={state}"));
    }

    let (code, stderr_bytes) = if meta_only {
        run_quit_on_rmeta(&mut cmd, Path::new(out))
    } else {
        let output = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .output()
            .expect("run recorded script");
        (output.status.code().unwrap_or(1), output.stderr)
    };

    if code == 0 && !meta_only && state != "-" {
        if let Ok(entries) = fs::read_dir(out) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("rlib") && p.is_file() {
                    if let Err(err) = normalize_rlib(&p) {
                        eprintln!("normalize {}: {err}", p.display());
                        exit(1);
                    }
                }
            }
        }
    }

    let stderr_str = String::from_utf8_lossy(&stderr_bytes);

    if code != 0 && tolerate {
        let own_rel = own.strip_prefix("/src").unwrap_or(own);
        let mut outside = collect_missing_from_stderr(&stderr_str, own_rel);
        if outside.is_empty() {
            outside = collect_broken_symlinks(Path::new(own), own_rel);
        }
        if outside.is_empty() && listed {
            let manifest = format!("{own_rel}/Cargo.toml");
            let manifest = manifest.strip_prefix('/').unwrap_or(&manifest);
            outside.insert(format!("{own_rel}\t{manifest}"));
        }
        if !outside.is_empty() {
            let mut body = String::new();
            for line in outside {
                body.push_str(&line);
                body.push('\n');
            }
            fs::write(&status_path, body).expect("write outside status");
            fs::write(Path::new(out).join(".outside"), b"").expect("write .outside");
            exit(0);
        }
    }

    let is_workspace = own == "/src" || own.starts_with("/src/");
    let mut rendered_log = String::new();
    let mut warnings: usize = 0;

    for line in stderr_str.lines() {
        match json::parse_rustc_message(line) {
            Some(json::RustcMessage::Diagnostic { level, rendered }) => {
                if is_workspace && level == "warning" {
                    warnings += 1;
                }
                if let Some(text) = rendered {
                    rendered_log.push_str(&text);
                }
            }
            Some(json::RustcMessage::Artifact { .. } | json::RustcMessage::Other) => {
                // Skip non-diagnostic JSON artifact messages.
            }
            None => {
                rendered_log.push_str(line);
                rendered_log.push('\n');
            }
        }
    }

    fs::write("/res/log", rendered_log.as_bytes()).expect("write /res/log");
    if !rendered_log.is_empty() && (!meta_only || code != 0) {
        let _ = std::io::stderr().write_all(rendered_log.as_bytes());
    }
    if is_workspace {
        fs::write(&status_path, format!("warnings={warnings}\n")).expect("write warnings status");
    } else {
        fs::write(&status_path, b"").expect("write empty status");
    }
    exit(code);
}

/// Run the recorded rustc invocation in its own process group and terminate it
/// as soon as rustc announces the metadata (.rmeta) artifact has been written.
fn run_quit_on_rmeta(cmd: &mut Command, out_dir: &Path) -> (i32, Vec<u8>) {
    cmd.stdout(Stdio::inherit()).stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn recorded script");
    let pid = child.id() as i32;
    let stderr = child.stderr.take().expect("piped stderr");
    let mut reader = BufReader::new(stderr);
    let mut captured = Vec::new();
    let mut line = String::new();
    let mut got_rmeta = false;

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                captured.extend_from_slice(line.as_bytes());
                if matches!(
                    json::parse_rustc_message(&line),
                    Some(json::RustcMessage::Artifact { ref emit }) if emit == "metadata"
                ) {
                    got_rmeta = true;
                    unsafe {
                        kill(-pid, SIGKILL);
                    }
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let status = child.wait().expect("wait recorded script");
    if got_rmeta {
        // Remove any temp subdirectories rustc had not yet cleaned up before SIGKILL.
        if let Ok(entries) = fs::read_dir(out_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                }
            }
        }
        return (0, Vec::new());
    }
    (status.code().unwrap_or(1), captured)
}

/// Re-apply explicit `packageEnv` overrides from the container environment so
/// they take precedence over any stale value captured in `spec.env` at plan time.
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

/// Normalize random incremental session tokens in `.rlib` ar archives in-place.
/// Only the ar member headers, GNU `//` long-filename table, and `lib.rmeta*`
/// metadata members contain `.<token>.rcgu.o` strings; large `.rcgu.o` object
/// payloads are skipped via seek so normalization takes < 1 ms even on 100 MB
/// archives. Large `lib.rmeta` members are streamed in overlapped chunks with
/// no arbitrary size cap.
fn normalize_rlib(path: &Path) -> std::io::Result<()> {
    normalize_rlib_with_chunk(path, NORMALIZE_CHUNK_SIZE, NORMALIZE_OVERLAP)
}

fn normalize_rlib_with_chunk(
    path: &Path,
    chunk_size: usize,
    overlap: usize,
) -> std::io::Result<()> {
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
        let size_str = std::str::from_utf8(&hdr[48..58]).unwrap_or("").trim();
        let size: u64 = match size_str.parse() {
            Ok(s) => s,
            Err(_) => break,
        };
        let member_start = match pos.checked_add(60) {
            Some(s) => s,
            None => break,
        };
        let member_end = match member_start.checked_add(size) {
            Some(e) if e <= file_len => e,
            _ => break,
        };
        let mut name_buf = [0u8; 16];
        name_buf.copy_from_slice(&hdr[0..16]);
        if zero_rcgu_tokens(&mut name_buf) {
            f.seek(SeekFrom::Start(pos))?;
            f.write_all(&name_buf)?;
        }
        let name = std::str::from_utf8(&hdr[0..16]).unwrap_or("").trim();
        let is_meta = name == "//" || name.starts_with("lib.rmeta");
        if is_meta && size > 0 {
            normalize_member_range(&mut f, member_start, size, chunk_size, overlap)?;
        }
        pos = match member_end.checked_add(size & 1) {
            Some(next) => next,
            None => break,
        };
    }
    Ok(())
}

fn normalize_member_range(
    f: &mut fs::File,
    member_start: u64,
    size: u64,
    chunk_size: usize,
    overlap: usize,
) -> std::io::Result<()> {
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

/// Replace `.([a-z0-9]+).rcgu.o` tokens with same-length `'0'` bytes in-place.
fn zero_rcgu_tokens(buf: &mut [u8]) -> bool {
    const SUFFIX: &[u8] = b".rcgu.o";
    let mut changed = false;
    let mut i = 0;
    while i + SUFFIX.len() <= buf.len() {
        if &buf[i..i + SUFFIX.len()] == SUFFIX {
            let mut start = i;
            while start > 0 && is_lower_alnum(buf[start - 1]) {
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

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn collect_missing_from_stderr(stderr: &str, own_rel: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let patterns: &[(&str, char, &str)] = &[
        ("couldn't read `", '`', ""),
        ("couldn't find file `", '`', ""),
        ("couldn\u{2019}t read `", '`', ""),
        ("couldn\u{2019}t find file `", '`', ""),
        ("folder '", '\'', " does not exist"),
    ];
    for &(needle, close, suffix) in patterns {
        let mut rest = stderr;
        while let Some(idx) = rest.find(needle) {
            let after = &rest[idx + needle.len()..];
            if let Some(end) = after.find(close) {
                let raw = &after[..end];
                let trailing = &after[end + close.len_utf8()..];
                if suffix.is_empty() || trailing.starts_with(suffix) {
                    let abs = lexical_abs(Path::new("/src"), Path::new(raw));
                    if let Some(rel) = abs.to_str().and_then(|s| s.strip_prefix("/src/")) {
                        if !rel.is_empty() && !abs.exists() {
                            out.insert(format!("{own_rel}\t{rel}"));
                        }
                    }
                }
                rest = trailing;
            } else {
                break;
            }
        }
    }
    out
}

fn collect_broken_symlinks(root: &Path, own_rel: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            let ft = meta.file_type();
            if ft.is_symlink() {
                if !p.exists() {
                    if let Ok(target) = fs::read_link(&p) {
                        let base = p.parent().unwrap_or(Path::new("/src"));
                        let abs = lexical_abs(base, &target);
                        if let Some(rel) = abs.to_str().and_then(|s| s.strip_prefix("/src/")) {
                            if !abs.exists() {
                                out.insert(format!("{own_rel}\t{rel}"));
                            }
                        }
                    }
                }
            } else if ft.is_dir() {
                stack.push(p);
            }
        }
    }
    out
}

fn lexical_abs(base: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::RootDir => stack.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(s) => stack.push(s.to_os_string()),
            Component::Prefix(_) => {}
        }
    }
    let mut res = PathBuf::from("/");
    for s in stack {
        res.push(s);
    }
    res
}

/// Extract the unit identifier from an action script path by stripping `.json` or `.sh`.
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

/// Unpack `/view/inputs.tar` into `/` when present.
fn unpack_view_tar() {
    if Path::new("/view/inputs.tar").is_file() {
        let st = Command::new("tar")
            .args(["-xf", "/view/inputs.tar", "-C", "/"])
            .status()
            .unwrap_or_else(|e| {
                eprintln!("unpack /view/inputs.tar: {e}");
                exit(1);
            });
        if !st.success() {
            exit(1);
        }
    }
}

/// Replay a test invocation recorded by Cargo's runner or rustdoc.
///   unit run <package> <script> <cargo-tmpdir> [dependency-outputs...]
fn cmd_run(args: &[String]) {
    if args.len() < 3 {
        eprintln!("usage: unit run <package> <script> <cargo-tmpdir> [deps...]");
        exit(2);
    }
    let script = &args[1];
    let temporary = &args[2];
    let deps = &args[3..];
    fs::create_dir_all("/res").expect("mkdir /res");
    let id = unit_id_from_script(script, "test");
    let outcome = format!("/res/{id}.test");

    if deps.iter().any(|dep| Path::new(dep).join(".outside").exists()) {
        fs::write(&outcome, b"").expect("write outcome");
        exit(0);
    }
    unpack_view_tar();
    if !temporary.is_empty() {
        fs::create_dir_all(temporary).expect("mkdir cargo-tmpdir");
    }
    let mut spec = json::ActionSpec::read(Path::new(script)).unwrap_or_else(|e| {
        eprintln!("unit run: {e}");
        exit(1);
    });
    let pkg_env_keys = env::var(PACKAGE_ENV_KEYS_VAR).ok();
    apply_package_env_overrides(&mut spec.env, pkg_env_keys.as_deref(), |k| env::var(k).ok());
    spec.env.remove(PACKAGE_ENV_KEYS_VAR);
    let cfg = runner::RunConfig::from_env();
    let code = runner::run_test_spec(&spec, &cfg);
    if code == 0 {
        fs::write(&outcome, b"").expect("write outcome");
    } else {
        fs::write(&outcome, format!("{code}\n")).expect("write outcome");
    }
    exit(code);
}

/// Run a third-party build script in its own step and archive OUT_DIR.
///   unit script-run <recorded command> <OUT_DIR> <package directory>
fn cmd_script_run(args: &[String]) {
    if args.len() < 3 {
        eprintln!("usage: unit script-run <script> <out> <package-dir>");
        exit(2);
    }
    let script = &args[0];
    let out = &args[1];
    let directory = &args[2];
    fs::create_dir_all("/res").expect("mkdir /res");
    fs::create_dir_all(out).expect("mkdir out");
    unpack_view_tar();
    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .to_string();
    let spec = json::ActionSpec::read(Path::new(script)).unwrap_or_else(|e| {
        eprintln!("unit script-run: {e}");
        exit(1);
    });
    let output = Command::new(&spec.argv[0])
        .args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .env("NUM_JOBS", &jobs)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .expect("run build script");
    fs::write("/res/stdout", &output.stdout).expect("write stdout");

    let mut status_str = output.status.code().unwrap_or(1).to_string();
    if status_str == "0" {
        let base = Path::new(directory);
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let watched = line
                .strip_prefix("cargo::rerun-if-changed=")
                .or_else(|| line.strip_prefix("cargo:rerun-if-changed="));
            if let Some(w) = watched {
                let resolved = realpath_m(base, Path::new(w));
                if resolved == Path::new("/src") || resolved.starts_with("/src") {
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
            .expect("tar out");
        if !st.success() {
            exit(1);
        }
    }
    fs::write("/res/status", format!("{status_str}\n")).expect("write status");
}

/// Report workspace symlinks under /src that point inside /src.
fn cmd_links() {
    let root = Path::new("/src");
    let mut results: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            let ft = meta.file_type();
            if ft.is_symlink() {
                let linked = realpath_m(root, &p);
                if let (Ok(rel), Ok(target)) = (p.strip_prefix(root), linked.strip_prefix(root)) {
                    if let (Some(r), Some(t)) = (rel.to_str(), target.to_str()) {
                        results.insert(format!("{r}\t{t}"));
                    }
                }
            } else if ft.is_dir() {
                stack.push(p);
            }
        }
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in results {
        let _ = writeln!(out, "{line}");
    }
}

/// Resolve a path like `realpath -m`: follow existing symlink prefixes and
/// lexically normalize any missing suffix.
fn realpath_m(base: &Path, path: &Path) -> PathBuf {
    let mut cur = lexical_abs(base, path);
    for _ in 0..40 {
        if let Ok(canon) = fs::canonicalize(&cur) {
            return canon;
        }
        // Walk up until we find the deepest existing ancestor or symlink.
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        let mut probe = cur.clone();
        let mut expanded = false;
        while let Some(name) = probe.file_name().map(|n| n.to_os_string()) {
            if let Ok(meta) = fs::symlink_metadata(&probe) {
                if meta.file_type().is_symlink() {
                    if let Ok(target) = fs::read_link(&probe) {
                        let parent = probe.parent().unwrap_or(Path::new("/"));
                        let mut next = lexical_abs(parent, &target);
                        for part in suffix.into_iter().rev() {
                            next.push(part);
                        }
                        cur = lexical_abs(Path::new("/"), &next);
                        expanded = true;
                        break;
                    }
                } else if let Ok(canon) = fs::canonicalize(&probe) {
                    let mut next = canon;
                    for part in suffix.into_iter().rev() {
                        next.push(part);
                    }
                    return lexical_abs(Path::new("/"), &next);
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
        let size_str = format!("{}", body.len());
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
        let got = collect_missing_from_stderr(stderr, "crates/assets");
        assert!(got.is_empty());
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
        // Long filename table with random rcgu token
        write_ar_member(&mut archive, "//", b"foo.ab12cd34ef56.rcgu.o/\n");
        // lib.rmeta with a token placed right across a 64-byte chunk boundary
        let mut rmeta = vec![b'X'; 56];
        rmeta.extend_from_slice(b"crate.9z8y7x6w5v4u.rcgu.o");
        rmeta.extend_from_slice(&[b'Y'; 64]);
        rmeta.extend_from_slice(b"tail.1a2b3c4d.rcgu.o");
        write_ar_member(&mut archive, "lib.rmeta", &rmeta);
        // Object member payload must NOT be modified, though its header name is
        let obj_body = b"keep.deadbeef1234.rcgu.o";
        write_ar_member(&mut archive, "a.1234abcd.rcgu.o", obj_body);

        let tmp = env::temp_dir().join(format!(
            "dagger-unit-norm-chunk-{}.rlib",
            std::process::id()
        ));
        fs::write(&tmp, &archive).expect("write temp rlib");
        normalize_rlib_with_chunk(&tmp, 64, 32).expect("normalize");
        let after = fs::read(&tmp).expect("read normalized");
        let _ = fs::remove_file(&tmp);

        let text = String::from_utf8_lossy(&after);
        assert!(text.contains("foo.000000000000.rcgu.o/"), "long filename table normalized");
        assert!(text.contains("crate.000000000000.rcgu.o"), "boundary-spanning token in lib.rmeta normalized");
        assert!(text.contains("tail.00000000.rcgu.o"), "trailing token in lib.rmeta normalized");
        assert!(text.contains("keep.deadbeef1234.rcgu.o"), "object payload left untouched");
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
        apply_package_env_overrides(
            &mut spec_env,
            Some("BASE_TAG,NEW_VAR"),
            |k| container_env.get(k).cloned(),
        );
        assert_eq!(spec_env.get("BASE_TAG").map(String::as_str), Some("fresh-override"));
        assert_eq!(spec_env.get("NEW_VAR").map(String::as_str), Some("added-val"));
        assert_eq!(spec_env.get("PATH").map(String::as_str), Some("/usr/bin:/t/deps"));
        assert_eq!(spec_env.get("KEEP_ME").map(String::as_str), Some("from-cargo"));
    }
}
