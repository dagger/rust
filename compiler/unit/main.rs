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

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{exit, Command, Stdio};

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

    let file_name = Path::new(script)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unit");
    let id = file_name
        .strip_suffix(".json")
        .or_else(|| file_name.strip_suffix(".sh"))
        .unwrap_or(file_name);
    let status_path = format!("/res/{id}.status");

    fs::create_dir_all("/res").expect("mkdir /res");
    fs::create_dir_all(out).expect("mkdir out");

    if deps.iter().any(|dep| Path::new(dep).join(".outside").exists()) {
        fs::write(Path::new(out).join(".outside"), b"").expect("write .outside");
        fs::write(&status_path, b"").expect("write status");
        exit(0);
    }

    if Path::new("/view/inputs.tar").is_file() {
        let st = Command::new("tar")
            .args(["-xf", "/view/inputs.tar", "-C", "/"])
            .status()
            .expect("tar");
        if !st.success() {
            exit(1);
        }
    }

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

    let spec = json::ActionSpec::read(Path::new(script)).unwrap_or_else(|e| {
        eprintln!("unit compile: {e}");
        exit(1);
    });
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env);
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
        if line.starts_with(r#"{"$message_type":"diagnostic""#) {
            if is_workspace && line.contains(r#""level":"warning""#) {
                warnings += 1;
            }
            if let Some(text) = extract_json_rendered(line) {
                rendered_log.push_str(&text);
            }
        } else if line.starts_with(r#"{"$message_type""#) {
            // Skip non-diagnostic JSON artifact messages.
        } else {
            rendered_log.push_str(line);
            rendered_log.push('\n');
        }
    }

    fs::write("/res/log", rendered_log.as_bytes()).expect("write /res/log");
    if !rendered_log.is_empty() && !meta_only {
        let _ = std::io::stderr().write_all(rendered_log.as_bytes());
    } else if !rendered_log.is_empty() && code != 0 {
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
            setsid();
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
                if line.contains(r#""$message_type":"artifact""#) && line.contains(r#""emit":"metadata""#) {
                    got_rmeta = true;
                    unsafe {
                        kill(-pid, 9);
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

/// Normalize random incremental session tokens in `.rlib` ar archives in-place.
/// Only the ar member headers, GNU `//` long-filename table, and `lib.rmeta*`
/// metadata members contain `.<token>.rcgu.o` strings; large `.rcgu.o` object
/// payloads are skipped via seek so normalization takes < 1 ms even on 100 MB
/// archives.
fn normalize_rlib(path: &Path) -> std::io::Result<()> {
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
        let mut name_buf = [0u8; 16];
        name_buf.copy_from_slice(&hdr[0..16]);
        if zero_rcgu_tokens(&mut name_buf) {
            f.seek(SeekFrom::Start(pos))?;
            f.write_all(&name_buf)?;
        }
        let name = std::str::from_utf8(&hdr[0..16]).unwrap_or("").trim();
        let is_meta = name == "//" || name.starts_with("lib.rmeta");
        if is_meta && size > 0 && size <= 64 * 1024 * 1024 {
            let mut body = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(pos + 60))?;
            f.read_exact(&mut body)?;
            if zero_rcgu_tokens(&mut body) {
                f.seek(SeekFrom::Start(pos + 60))?;
                f.write_all(&body)?;
            }
        }
        let advance = 60 + size + (size & 1);
        pos += advance;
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
    for needle in ["couldn't read `", "couldn't find file `", "couldn\u{2019}t read `", "couldn\u{2019}t find file `"] {
        let mut rest = stderr;
        while let Some(idx) = rest.find(needle) {
            let after = &rest[idx + needle.len()..];
            if let Some(end) = after.find('`') {
                let raw = &after[..end];
                let abs = lexical_abs(Path::new("/src"), Path::new(raw));
                if let Some(rel) = abs.to_str().and_then(|s| s.strip_prefix("/src/")) {
                    if !abs.exists() {
                        out.insert(format!("{own_rel}\t{rel}"));
                    }
                }
                rest = &after[end + 1..];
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

/// Extract and unescape the `"rendered":"..."` field from a rustc JSON diagnostic line.
fn extract_json_rendered(line: &str) -> Option<String> {
    let key = r#""rendered":""#;
    let start = line.rfind(key)? + key.len();
    let bytes = line.as_bytes();
    let mut i = start;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(out),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'u' if i + 4 < bytes.len() => {
                        if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 5]) {
                            if let Ok(code) = u32::from_str_radix(hex, 16) {
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                }
                            }
                        }
                        i += 4;
                    }
                    other => out.push(other as char),
                }
                i += 1;
            }
            _ => {
                let s = &line[i..];
                let ch = s.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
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
    let file_name = Path::new(script)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("test");
    let id = file_name
        .strip_suffix(".json")
        .or_else(|| file_name.strip_suffix(".sh"))
        .unwrap_or(file_name);
    let outcome = format!("/res/{id}.test");

    if deps.iter().any(|dep| Path::new(dep).join(".outside").exists()) {
        fs::write(&outcome, b"").expect("write outcome");
        exit(0);
    }
    if Path::new("/view/inputs.tar").is_file() {
        let st = Command::new("tar")
            .args(["-xf", "/view/inputs.tar", "-C", "/"])
            .status()
            .expect("tar");
        if !st.success() {
            exit(1);
        }
    }
    if !temporary.is_empty() {
        fs::create_dir_all(temporary).expect("mkdir cargo-tmpdir");
    }
    let spec = json::ActionSpec::read(Path::new(script)).unwrap_or_else(|e| {
        eprintln!("unit run: {e}");
        exit(1);
    });
    let code = Command::new(&spec.argv[0])
        .args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .status()
        .map(|s| s.code().unwrap_or(1))
        .unwrap_or(1);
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
    if Path::new("/view/inputs.tar").is_file() {
        let st = Command::new("tar")
            .args(["-xf", "/view/inputs.tar", "-C", "/"])
            .status()
            .expect("tar");
        if !st.success() {
            exit(1);
        }
    }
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
