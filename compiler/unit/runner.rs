//! Nextest-style per-test-case runner for standard Rust `libtest` binaries.
//!
//! Instead of executing all tests inside a single OS process (where `set_var`,
//! `set_current_dir`, global mutex poisoning, or `abort()` bleed across tests),
//! this runner discovers test cases via `--list --format terse` and executes
//! each test in its own isolated child process (`setsid()` process group) across
//! a bounded worker pool.
//!
//! Non-`libtest` binaries (doctests, `harness = false` custom harnesses, or any
//! binary whose `--list --format terse` output is non-standard) fall back
//! transparently to executing `spec.argv` directly.

use crate::json::ActionSpec;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[repr(C, align(8))]
struct SigInfo {
    si_signo: i32,
    _rest: [u8; 124],
}

impl SigInfo {
    fn zeroed() -> Self {
        Self {
            si_signo: 0,
            _rest: [0; 124],
        }
    }
}

extern "C" {
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn waitid(idtype: i32, id: u32, infop: *mut SigInfo, options: i32) -> i32;
}

const SIGKILL: i32 = 9;
const P_PID: i32 = 1;
const WNOHANG: i32 = 1;
const WEXITED: i32 = 4;
const WNOWAIT: i32 = 0x0100_0000;
const DEFAULT_SLOW_TIMEOUT_SECS: u64 = 60;
const DEFAULT_MAX_THREADS: usize = 16;
const DEFAULT_FAILED_OUT_PATH: &str = "/res/failed";
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct RunConfig {
    /// Retries per failing test case (0 = run once, 2 = up to 3 attempts total).
    pub retries: usize,
    /// Hard per-test timeout in seconds (0 = disabled).
    pub timeout_secs: u64,
    /// Slow-test warning threshold in seconds (0 = disabled).
    pub slow_timeout_secs: u64,
    /// Optional substring filter matching test names (empty = run all).
    pub filter: String,
    /// Optional exact test case allowlist (empty = run all matching `filter`).
    pub exact_cases: BTreeSet<String>,
    /// Optional path where failing test case names (one per line) are recorded.
    pub failed_out: Option<PathBuf>,
    /// Maximum concurrent test processes.
    pub threads: usize,
    /// Stop starting new tests after the first permanent failure.
    pub fail_fast: bool,
}

fn resolve_threads(available: usize, env_val: Option<&str>) -> usize {
    if let Some(n) = env_val.and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0) {
        return n;
    }
    available.clamp(1, DEFAULT_MAX_THREADS)
}

fn parse_case_lines(raw: &str, out: &mut BTreeSet<String>) {
    for line in raw.lines() {
        let name = line.trim();
        if !name.is_empty() {
            out.insert(name.to_string());
        }
    }
}

impl RunConfig {
    pub fn from_env() -> Self {
        let retries = env::var("UNIT_TEST_RETRIES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let timeout_secs = env::var("UNIT_TEST_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let slow_timeout_secs = env::var("UNIT_TEST_SLOW_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_SLOW_TIMEOUT_SECS);
        let filter = env::var("UNIT_TEST_FILTER").unwrap_or_default();
        let mut exact_cases = BTreeSet::new();
        if let Ok(raw) = env::var("UNIT_TEST_CASES") {
            parse_case_lines(&raw, &mut exact_cases);
        }
        if let Ok(path) = env::var("UNIT_TEST_CASES_FILE") {
            if !path.is_empty() {
                match fs::read_to_string(&path) {
                    Ok(raw) => parse_case_lines(&raw, &mut exact_cases),
                    Err(err) => eprintln!("unit: warning: failed to read {path}: {err}"),
                }
            }
        }
        let failed_out = match env::var("UNIT_TEST_FAILED_OUT") {
            Ok(v) if !v.is_empty() => Some(PathBuf::from(v)),
            _ if Path::new("/res").is_dir() => Some(PathBuf::from(DEFAULT_FAILED_OUT_PATH)),
            _ => None,
        };
        let available = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let threads = resolve_threads(available, env::var("UNIT_TEST_THREADS").ok().as_deref());
        let fail_fast = env::var("UNIT_TEST_FAIL_FAST")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Self {
            retries,
            timeout_secs,
            slow_timeout_secs,
            filter,
            exact_cases,
            failed_out,
            threads,
            fail_fast,
        }
    }
}

fn write_failed_cases(cfg: &RunConfig, names: &[&str]) {
    let Some(path) = &cfg.failed_out else {
        return;
    };
    let mut body = String::new();
    for name in names {
        body.push_str(name);
        body.push('\n');
    }
    if let Err(err) = fs::write(path, body.as_bytes()) {
        eprintln!("unit: warning: failed to write {}: {err}", path.display());
    }
}

fn kill_pgid(pid: i32) {
    if pid > 0 {
        unsafe {
            kill(-pid, SIGKILL);
        }
    }
}

/// Wait for `pid` to exit without reaping it (`WNOWAIT`).
///
/// Leaving the child as an unreaped zombie guarantees the kernel cannot
/// recycle `pid` while we drain stdout/stderr pipes and (if an orphaned
/// grandchild still holds a pipe open) kill process group `-pid`.
fn wait_for_exit_unreaped(pid: u32, nonblocking: bool) -> io::Result<bool> {
    let mut flags = WEXITED | WNOWAIT;
    if nonblocking {
        flags |= WNOHANG;
    }
    loop {
        let mut info = SigInfo::zeroed();
        let rc = unsafe { waitid(P_PID, pid, &mut info, flags) };
        if rc == 0 {
            return Ok(info.si_signo != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Entry point called by `cmd_run`. Returns the process exit code to propagate.
pub fn run_test_spec(spec: &ActionSpec, cfg: &RunConfig) -> i32 {
    if !should_use_per_test_runner(spec) {
        write_failed_cases(cfg, &[]);
        return run_direct(spec);
    }

    let discovered = match discover_libtest(spec) {
        Some(d) => d,
        None => {
            write_failed_cases(cfg, &[]);
            return run_direct(spec);
        }
    };

    let extra_args = &spec.argv[1..];
    let want_ignored = extra_args.iter().any(|a| a == "--ignored");
    let include_ignored = extra_args.iter().any(|a| a == "--include-ignored");
    let show_output = extra_args
        .iter()
        .any(|a| a == "--nocapture" || a == "--show-output");

    let mut to_run: Vec<String> = Vec::new();
    let mut ignored_count: usize = 0;
    let mut filtered_out: usize = 0;

    for name in discovered.tests {
        if !cfg.exact_cases.is_empty() && !cfg.exact_cases.contains(&name) {
            filtered_out += 1;
            continue;
        }
        if !cfg.filter.is_empty() && !name.contains(&cfg.filter) {
            filtered_out += 1;
            continue;
        }
        let is_ignored = discovered.ignored.contains(&name);
        if want_ignored {
            if is_ignored {
                to_run.push(name);
            } else {
                filtered_out += 1;
            }
        } else if include_ignored || !is_ignored {
            to_run.push(name);
        } else {
            ignored_count += 1;
        }
    }

    let started = Instant::now();
    let total = to_run.len();
    if total == 0 {
        write_failed_cases(cfg, &[]);
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "running 0 tests");
        let _ = writeln!(
            out,
            "\ntest result: ok. 0 passed; 0 failed; {ignored_count} ignored; 0 measured; {filtered_out} filtered out; finished in {:.2}s",
            started.elapsed().as_secs_f64()
        );
        return 0;
    }

    let workers = cfg.threads.max(1).min(total);
    {
        let mut out = io::stdout().lock();
        let _ = writeln!(
            out,
            "running {total} {} ({workers} {})",
            if total == 1 { "test" } else { "tests" },
            if workers == 1 { "worker" } else { "workers" }
        );
    }

    let next_idx = AtomicUsize::new(0);
    let stop_flag = AtomicBool::new(false);
    let results: Mutex<Vec<Option<TestResult>>> = Mutex::new((0..total).map(|_| None).collect());
    let io_lock = Mutex::new(());

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if cfg.fail_fast && stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= total {
                    break;
                }
                let name = &to_run[idx];
                let res = run_test_with_retries(spec, name, cfg);
                let failed = matches!(res.status, CaseStatus::Failed { .. } | CaseStatus::TimedOut);
                if failed {
                    stop_flag.store(true, Ordering::Relaxed);
                }
                {
                    let _guard = io_lock.lock().unwrap();
                    print_case_line(&res, cfg, show_output);
                }
                {
                    let mut slots = results.lock().unwrap();
                    slots[idx] = Some(res);
                }
            });
        }
    });

    let finished_slots = results.into_inner().unwrap();
    let mut passed: usize = 0;
    let mut flaky: usize = 0;
    let mut failed_cases: Vec<TestResult> = Vec::new();
    let mut skipped_fail_fast: usize = 0;

    for slot in finished_slots {
        match slot {
            None => skipped_fail_fast += 1,
            Some(res) => match res.status {
                CaseStatus::Passed => {
                    passed += 1;
                    if res.attempts > 1 {
                        flaky += 1;
                    }
                }
                CaseStatus::Failed { .. } | CaseStatus::TimedOut => {
                    failed_cases.push(res);
                }
            },
        }
    }

    if failed_cases.is_empty() || skipped_fail_fast > 0 {
        write_failed_cases(cfg, &[]);
    } else {
        let names: Vec<&str> = failed_cases.iter().map(|c| c.name.as_str()).collect();
        write_failed_cases(cfg, &names);
    }

    let mut out = io::stdout().lock();
    if !failed_cases.is_empty() {
        let _ = writeln!(out, "\nfailures:\n");
        for case in &failed_cases {
            let _ = writeln!(out, "---- {} ----", case.name);
            match &case.status {
                CaseStatus::TimedOut => {
                    let _ = writeln!(
                        out,
                        "timed out after {}s (killed process group)",
                        cfg.timeout_secs
                    );
                }
                CaseStatus::Failed { code, signal } => {
                    if let Some(sig) = signal {
                        let _ = writeln!(out, "terminated by signal {} ({})", sig, signal_name(*sig));
                    } else if let Some(c) = code {
                        let _ = writeln!(out, "exited with status {c}");
                    }
                }
                CaseStatus::Passed => {}
            }
            if !case.stdout.is_empty() {
                let _ = out.write_all(&case.stdout);
                if !case.stdout.ends_with(b"\n") {
                    let _ = writeln!(out);
                }
            }
            if !case.stderr.is_empty() {
                let _ = out.write_all(&case.stderr);
                if !case.stderr.ends_with(b"\n") {
                    let _ = writeln!(out);
                }
            }
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "failures:");
        for case in &failed_cases {
            let _ = writeln!(out, "    {}", case.name);
        }
    }

    let verdict = if failed_cases.is_empty() { "ok" } else { "FAILED" };
    let flaky_note = if flaky > 0 {
        format!(" ({flaky} flaky)")
    } else {
        String::new()
    };
    let skipped_note = if skipped_fail_fast > 0 {
        format!("; {skipped_fail_fast} skipped (fail-fast)")
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "\ntest result: {verdict}. {passed} passed{flaky_note}; {} failed; {ignored_count} ignored; 0 measured; {filtered_out} filtered out{skipped_note}; finished in {:.2}s",
        failed_cases.len(),
        started.elapsed().as_secs_f64()
    );
    let _ = out.flush();

    if failed_cases.is_empty() {
        0
    } else {
        101
    }
}

fn should_use_per_test_runner(spec: &ActionSpec) -> bool {
    if spec.kind != "run" || spec.argv.is_empty() {
        return false;
    }
    for arg in &spec.argv[1..] {
        if arg == "--list"
            || arg == "--exact"
            || arg == "--help"
            || arg == "-h"
            || arg == "--test-threads"
            || arg.starts_with("--test-threads=")
        {
            return false;
        }
    }
    true
}

fn run_direct(spec: &ActionSpec) -> i32 {
    if spec.argv.is_empty() {
        return 1;
    }
    Command::new(&spec.argv[0])
        .args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .status()
        .map(status_to_code)
        .unwrap_or(1)
}

struct Discovered {
    tests: Vec<String>,
    ignored: BTreeSet<String>,
}

fn discover_libtest(spec: &ActionSpec) -> Option<Discovered> {
    let base_args: Vec<&str> = spec.argv[1..]
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--ignored" && *a != "--include-ignored" && *a != "--nocapture" && *a != "--show-output")
        .collect();

    let all_out = Command::new(&spec.argv[0])
        .args(&base_args)
        .args(["--list", "--format", "terse"])
        .current_dir(&spec.cwd)
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !all_out.status.success() {
        return None;
    }
    let tests = parse_terse_list(&String::from_utf8_lossy(&all_out.stdout))?;

    let mut ignored = BTreeSet::new();
    if !tests.is_empty() {
        if let Ok(ign_out) = Command::new(&spec.argv[0])
            .args(&base_args)
            .args(["--list", "--ignored", "--format", "terse"])
            .current_dir(&spec.cwd)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            if ign_out.status.success() {
                if let Some(list) = parse_terse_list(&String::from_utf8_lossy(&ign_out.stdout)) {
                    for name in list {
                        ignored.insert(name);
                    }
                }
            }
        }
    }

    Some(Discovered { tests, ignored })
}

/// Parse `libtest --list --format terse` output.
/// Returns `None` if any non-empty line does not match `<name>: test` or `<name>: benchmark`,
/// signalling a non-standard harness that should fall back to direct execution.
fn parse_terse_list(stdout: &str) -> Option<Vec<String>> {
    let mut tests = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_suffix(": test") {
            if name.is_empty() {
                return None;
            }
            tests.push(name.to_string());
        } else {
            let name = line.strip_suffix(": benchmark")?;
            if name.is_empty() {
                return None;
            }
        }
    }
    Some(tests)
}

#[derive(Debug)]
enum CaseStatus {
    Passed,
    Failed { code: Option<i32>, signal: Option<i32> },
    TimedOut,
}

#[derive(Debug)]
struct TestResult {
    name: String,
    status: CaseStatus,
    elapsed: Duration,
    attempts: usize,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_test_with_retries(spec: &ActionSpec, name: &str, cfg: &RunConfig) -> TestResult {
    let max_attempts = cfg.retries.saturating_add(1);
    let mut last: Option<TestResult> = None;
    for attempt in 1..=max_attempts {
        let mut res = run_single_attempt(spec, name, cfg);
        res.attempts = attempt;
        if matches!(res.status, CaseStatus::Passed) {
            return res;
        }
        last = Some(res);
    }
    last.expect("at least one attempt")
}

fn run_single_attempt(spec: &ActionSpec, name: &str, cfg: &RunConfig) -> TestResult {
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..])
        .arg("--exact")
        .arg(name);
    if !spec.argv[1..].iter().any(|a| a == "--nocapture") {
        cmd.arg("--nocapture");
    }
    cmd.current_dir(&spec.cwd)
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return TestResult {
                name: name.to_string(),
                status: CaseStatus::Failed {
                    code: Some(1),
                    signal: None,
                },
                elapsed: started.elapsed(),
                attempts: 1,
                stdout: Vec::new(),
                stderr: format!("failed to spawn test binary: {err}\n").into_bytes(),
            };
        }
    };
    let pid_u32 = child.id();
    let pid = pid_u32 as i32;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        let _ = out_tx.send(buf);
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        let _ = err_tx.send(buf);
    });

    let deadline = if cfg.timeout_secs > 0 {
        Some(started + Duration::from_secs(cfg.timeout_secs))
    } else {
        None
    };

    // Wait for the child to exit (or time out) WITHOUT reaping `pid` yet.
    // Keeping `pid` unreaped guarantees the kernel cannot reuse it while we
    // drain pipes and (if needed) SIGKILL process group `-pid`.
    let (timed_out, waited_unreaped): (bool, bool) = match deadline {
        None => match wait_for_exit_unreaped(pid_u32, false) {
            Ok(_) => (false, true),
            Err(_) => (false, false),
        },
        Some(dl) => {
            let mut sleep_ms: u64 = 1;
            loop {
                match wait_for_exit_unreaped(pid_u32, true) {
                    Ok(true) => break (false, true),
                    Ok(false) => {
                        if Instant::now() >= dl {
                            kill_pgid(pid);
                            break (true, true);
                        }
                        thread::sleep(Duration::from_millis(sleep_ms));
                        sleep_ms = (sleep_ms * 2).min(5);
                    }
                    Err(_) => break (false, false),
                }
            }
        }
    };

    let (exit_status, stdout, stderr) = if waited_unreaped {
        // Wait briefly for stdout/stderr pipes to reach EOF. If a leaked
        // grandchild inherited a pipe and is still alive after the test exited,
        // kill the process group while `child` is still unreaped (no PID reuse).
        let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
        let mut pgid_killed = timed_out;
        let mut drain_pipe = |rx: mpsc::Receiver<Vec<u8>>| -> Vec<u8> {
            let rem = drain_deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rem) {
                Ok(buf) => buf,
                Err(_) => {
                    if !pgid_killed {
                        kill_pgid(pid);
                        pgid_killed = true;
                    }
                    rx.recv().unwrap_or_default()
                }
            }
        };
        let stdout = drain_pipe(out_rx);
        let stderr = drain_pipe(err_rx);
        let exit_status = child.wait().ok();
        (exit_status, stdout, stderr)
    } else {
        // Fallback if waitid is unavailable: reap directly and never kill(-pid) post-reap.
        let exit_status = child.wait().ok();
        let stdout = out_rx.recv().unwrap_or_default();
        let stderr = err_rx.recv().unwrap_or_default();
        (exit_status, stdout, stderr)
    };
    let _ = out_handle.join();
    let _ = err_handle.join();

    let elapsed = started.elapsed();
    let status = if timed_out {
        CaseStatus::TimedOut
    } else if let Some(st) = exit_status {
        if st.success() {
            CaseStatus::Passed
        } else {
            CaseStatus::Failed {
                code: st.code(),
                signal: st.signal(),
            }
        }
    } else {
        CaseStatus::Failed {
            code: Some(1),
            signal: None,
        }
    };

    TestResult {
        name: name.to_string(),
        status,
        elapsed,
        attempts: 1,
        stdout,
        stderr,
    }
}

fn print_case_line(res: &TestResult, cfg: &RunConfig, show_output: bool) {
    let ms = res.elapsed.as_millis();
    let slow = cfg.slow_timeout_secs > 0
        && !matches!(res.status, CaseStatus::TimedOut)
        && res.elapsed >= Duration::from_secs(cfg.slow_timeout_secs);
    let slow_tag = if slow { " (SLOW)" } else { "" };

    let mut out = io::stdout().lock();
    match &res.status {
        CaseStatus::Passed if res.attempts > 1 => {
            let max_attempts = cfg.retries.saturating_add(1);
            let _ = writeln!(
                out,
                "   FLAKY [{ms:>6}ms] {} (passed on attempt {}/{max_attempts}){slow_tag}",
                res.name, res.attempts
            );
        }
        CaseStatus::Passed => {
            let _ = writeln!(out, "    PASS [{ms:>6}ms] {}{slow_tag}", res.name);
        }
        CaseStatus::Failed { code, signal } => {
            let detail = match (signal, code) {
                (Some(sig), _) => format!(" (signal {sig} / {})", signal_name(*sig)),
                (None, Some(c)) => format!(" (exit {c})"),
                (None, None) => String::new(),
            };
            let _ = writeln!(out, "    FAIL [{ms:>6}ms] {}{detail}{slow_tag}", res.name);
        }
        CaseStatus::TimedOut => {
            let _ = writeln!(
                out,
                " TIMEOUT [{ms:>6}ms] {} (exceeded {}s)",
                res.name, cfg.timeout_secs
            );
        }
    }

    if show_output && matches!(res.status, CaseStatus::Passed) {
        if !res.stdout.is_empty() {
            let _ = out.write_all(&res.stdout);
            if !res.stdout.ends_with(b"\n") {
                let _ = writeln!(out);
            }
        }
        if !res.stderr.is_empty() {
            let _ = out.write_all(&res.stderr);
            if !res.stderr.ends_with(b"\n") {
                let _ = writeln!(out);
            }
        }
    }
    let _ = out.flush();
}

fn status_to_code(st: ExitStatus) -> i32 {
    if let Some(code) = st.code() {
        code
    } else if let Some(sig) = st.signal() {
        128 + sig
    } else {
        1
    }
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        4 => "SIGILL",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => "SIG",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("unit-runner-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn compile_test_bin(dir: &Path, name: &str, src: &str, libtest: bool) -> PathBuf {
        let rs = dir.join(format!("{name}.rs"));
        let bin = dir.join(name);
        fs::write(&rs, src).unwrap();
        let mut cmd = Command::new("rustc");
        cmd.arg("--edition=2021");
        if libtest {
            cmd.arg("--test");
        }
        let st = cmd.arg(&rs).arg("-o").arg(&bin).status().unwrap();
        assert!(st.success(), "rustc failed for {name}");
        bin
    }

    fn make_spec(bin: &Path, kind: &str, extra_args: &[&str], env: BTreeMap<String, String>) -> ActionSpec {
        let mut argv = vec![bin.to_string_lossy().into_owned()];
        argv.extend(extra_args.iter().map(|s| s.to_string()));
        ActionSpec {
            argv,
            cwd: bin.parent().unwrap().to_string_lossy().into_owned(),
            env,
            kind: kind.to_string(),
        }
    }

    fn is_process_alive(pid: i32) -> bool {
        if unsafe { kill(pid, 0) } != 0 {
            return false;
        }
        // Under a non-reaping PID 1 (e.g. python in a container without init),
        // a SIGKILLed orphan becomes a zombie ('Z') whose entry remains in the
        // PID table until PID 1 exits, so `kill(pid, 0)` still returns 0.
        if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) {
            if status.lines().any(|l| l.starts_with("State:\tZ")) {
                return false;
            }
        }
        true
    }

    fn default_cfg() -> RunConfig {
        RunConfig {
            retries: 0,
            timeout_secs: 10,
            slow_timeout_secs: 60,
            filter: String::new(),
            exact_cases: BTreeSet::new(),
            failed_out: None,
            threads: 4,
            fail_fast: false,
        }
    }

    #[test]
    fn wait_for_exit_unreaped_leaves_child_reapable() {
        let mut child = Command::new("true").spawn().unwrap();
        assert!(wait_for_exit_unreaped(child.id(), false).unwrap());
        // Child must still be unreaped so `child.wait()` collects its exit status.
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn parse_terse_list_accepts_libtest_and_rejects_custom() {
        assert_eq!(
            parse_terse_list("a::b: test\nc::bench: benchmark\nd: test\n"),
            Some(vec!["a::b".to_string(), "d".to_string()])
        );
        assert_eq!(parse_terse_list(""), Some(vec![]));
        assert_eq!(parse_terse_list("custom harness output\n"), None);
        assert_eq!(parse_terse_list(": test\n"), None);
    }

    #[test]
    fn isolates_env_and_cwd_across_tests() {
        let dir = temp_dir("isolation");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let bin = compile_test_bin(
            &dir,
            "iso",
            r#"
            #[test]
            fn mutator_env_and_cwd() {
                std::env::set_var("LEAKED_VAR", "poison");
                std::env::set_current_dir("sub").unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            #[test]
            fn reader_sees_clean_state() {
                std::thread::sleep(std::time::Duration::from_millis(10));
                assert!(std::env::var("LEAKED_VAR").is_err(), "env leaked across tests");
                let cwd = std::env::current_dir().unwrap();
                assert!(!cwd.ends_with("sub"), "cwd leaked across tests: {}", cwd.display());
            }
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[], BTreeMap::new());
        let code = run_test_spec(&spec, &default_cfg());
        assert_eq!(code, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn abort_in_one_test_does_not_kill_siblings() {
        let dir = temp_dir("abort");
        let marker = dir.join("sibling_ran");
        let bin = compile_test_bin(
            &dir,
            "ab",
            r#"
            #[test]
            fn crashes_with_abort() {
                std::process::abort();
            }
            #[test]
            fn sibling_still_runs() {
                let p = std::env::var("SIBLING_MARKER").unwrap();
                std::fs::write(p, "ok").unwrap();
            }
            "#,
            true,
        );
        let mut env_map = BTreeMap::new();
        env_map.insert("SIBLING_MARKER".into(), marker.to_string_lossy().into_owned());
        let spec = make_spec(&bin, "run", &[], env_map);
        let mut cfg = default_cfg();
        cfg.threads = 1; // Even sequentially after abort, sibling must run!
        let code = run_test_spec(&spec, &cfg);
        assert_eq!(code, 101);
        assert_eq!(fs::read_to_string(&marker).unwrap(), "ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_kills_process_group_and_reaps_orphan_child() {
        let dir = temp_dir("timeout");
        let pidfile = dir.join("orphan.pid");
        let bin = compile_test_bin(
            &dir,
            "hang",
            r#"
            #[test]
            fn hangs_with_orphan() {
                let child = std::process::Command::new("sleep")
                    .arg("300")
                    .spawn()
                    .unwrap();
                let p = std::env::var("ORPHAN_PIDFILE").unwrap();
                std::fs::write(p, child.id().to_string()).unwrap();
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            }
            "#,
            true,
        );
        let mut env_map = BTreeMap::new();
        env_map.insert("ORPHAN_PIDFILE".into(), pidfile.to_string_lossy().into_owned());
        let spec = make_spec(&bin, "run", &[], env_map);
        let mut cfg = default_cfg();
        cfg.timeout_secs = 1;
        let t0 = Instant::now();
        let code = run_test_spec(&spec, &cfg);
        assert_eq!(code, 101);
        assert!(t0.elapsed() < Duration::from_secs(5), "timeout took too long: {:?}", t0.elapsed());

        let orphan_pid: i32 = fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        // Wait briefly for kernel process teardown, then verify orphan is dead (reaped or zombie).
        thread::sleep(Duration::from_millis(100));
        assert!(
            !is_process_alive(orphan_pid),
            "orphan child {orphan_pid} survived process-group kill"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retries_only_failing_test_without_rerunning_passing_sibling() {
        let dir = temp_dir("flaky");
        let flaky_file = dir.join("flaky_count");
        let stable_file = dir.join("stable_count");
        let bin = compile_test_bin(
            &dir,
            "flk",
            r#"
            fn bump(var: &str) -> usize {
                let p = std::env::var(var).unwrap();
                let n: usize = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
                std::fs::write(&p, n.to_string()).unwrap();
                n
            }
            #[test]
            fn flaky_passes_on_second_try() {
                let n = bump("FLAKY_FILE");
                assert!(n >= 2, "intentional flake on attempt {n}");
            }
            #[test]
            fn stable_runs_once() {
                bump("STABLE_FILE");
            }
            "#,
            true,
        );
        let mut env_map = BTreeMap::new();
        env_map.insert("FLAKY_FILE".into(), flaky_file.to_string_lossy().into_owned());
        env_map.insert("STABLE_FILE".into(), stable_file.to_string_lossy().into_owned());
        let spec = make_spec(&bin, "run", &[], env_map);
        let mut cfg = default_cfg();
        cfg.retries = 2;
        let code = run_test_spec(&spec, &cfg);
        assert_eq!(code, 0);
        assert_eq!(fs::read_to_string(&flaky_file).unwrap().trim(), "2");
        assert_eq!(fs::read_to_string(&stable_file).unwrap().trim(), "1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_harness_kind_runs_directly_once() {
        let dir = temp_dir("custom");
        let count_file = dir.join("count");
        let bin = compile_test_bin(
            &dir,
            "cust",
            r#"
            fn main() {
                let p = std::env::var("COUNT_FILE").unwrap();
                let n: usize = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
                std::fs::write(&p, n.to_string()).unwrap();
                println!("custom harness ok");
            }
            "#,
            false,
        );
        let mut env_map = BTreeMap::new();
        env_map.insert("COUNT_FILE".into(), count_file.to_string_lossy().into_owned());
        let spec = make_spec(&bin, "run-custom", &[], env_map);
        let code = run_test_spec(&spec, &default_cfg());
        assert_eq!(code, 0);
        assert_eq!(fs::read_to_string(&count_file).unwrap().trim(), "1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_tests_are_skipped_by_default_and_filter_works() {
        let dir = temp_dir("ignored");
        let bin = compile_test_bin(
            &dir,
            "ign",
            r#"
            #[test]
            fn alpha_ok() {}
            #[test]
            fn beta_fails() { panic!("boom"); }
            #[test]
            #[ignore]
            fn gamma_ignored() { panic!("must not run"); }
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[], BTreeMap::new());
        let mut cfg = default_cfg();
        cfg.filter = "alpha".to_string();
        assert_eq!(run_test_spec(&spec, &cfg), 0);

        cfg.filter = "gamma".to_string();
        assert_eq!(run_test_spec(&spec, &cfg), 0); // ignored, so not executed!
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_output_does_not_deadlock_pipes() {
        let dir = temp_dir("bigout");
        let bin = compile_test_bin(
            &dir,
            "big",
            r#"
            #[test]
            fn emits_512k_stdout_and_stderr() {
                let chunk = "x".repeat(4096);
                for _ in 0..64 {
                    println!("{chunk}");
                    eprintln!("{chunk}");
                }
            }
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[], BTreeMap::new());
        let code = run_test_spec(&spec, &default_cfg());
        assert_eq!(code, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaked_background_child_holding_stdout_does_not_hang() {
        let dir = temp_dir("leakfd");
        let pidfile = dir.join("leaked.pid");
        let bin = compile_test_bin(
            &dir,
            "leak",
            r#"
            #[test]
            fn spawns_sleep_and_returns_ok() {
                let child = std::process::Command::new("sleep")
                    .arg("300")
                    .spawn()
                    .unwrap();
                let p = std::env::var("LEAK_PIDFILE").unwrap();
                std::fs::write(p, child.id().to_string()).unwrap();
            }
            "#,
            true,
        );
        let mut env_map = BTreeMap::new();
        env_map.insert("LEAK_PIDFILE".into(), pidfile.to_string_lossy().into_owned());
        let spec = make_spec(&bin, "run", &[], env_map);
        let t0 = Instant::now();
        let code = run_test_spec(&spec, &default_cfg());
        assert_eq!(code, 0);
        assert!(t0.elapsed() < Duration::from_secs(3), "hung waiting on leaked child: {:?}", t0.elapsed());
        let leaked_pid: i32 = fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(
            !is_process_alive(leaked_pid),
            "leaked child {leaked_pid} still alive"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_threads_caps_default_and_honors_override() {
        assert_eq!(resolve_threads(0, None), 1);
        assert_eq!(resolve_threads(4, None), 4);
        assert_eq!(resolve_threads(16, None), 16);
        assert_eq!(resolve_threads(64, None), DEFAULT_MAX_THREADS);
        assert_eq!(resolve_threads(64, Some("32")), 32);
        assert_eq!(resolve_threads(64, Some("1")), 1);
        assert_eq!(resolve_threads(64, Some("0")), DEFAULT_MAX_THREADS);
        assert_eq!(resolve_threads(64, Some("bogus")), DEFAULT_MAX_THREADS);
    }

    #[test]
    fn failed_case_recording_and_exact_case_rerun_skips_passing_tests() {
        let dir = temp_dir("failed-cases");
        let counts_file = dir.join("counts.log");
        let failed_file = dir.join("failed.cases");
        let fixture_file = dir.join("workspace.fixture");
        let bin = compile_test_bin(
            &dir,
            "partial",
            r#"
            fn record(name: &str) {
                use std::io::Write;
                let p = std::env::var("COUNTS_FILE").unwrap();
                let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
                f.write_all(format!("{name}\n").as_bytes()).unwrap();
            }
            #[test]
            fn passing_one() { record("passing_one"); }
            #[test]
            fn passing_two() { record("passing_two"); }
            #[test]
            fn needs_workspace_fixture() {
                record("needs_workspace_fixture");
                let p = std::env::var("FIXTURE_FILE").unwrap();
                let body = std::fs::read_to_string(p).expect("missing workspace fixture");
                assert_eq!(body.trim(), "present");
            }
            "#,
            true,
        );
        let mut env_map = BTreeMap::new();
        env_map.insert("COUNTS_FILE".into(), counts_file.to_string_lossy().into_owned());
        env_map.insert("FIXTURE_FILE".into(), fixture_file.to_string_lossy().into_owned());
        let spec = make_spec(&bin, "run", &[], env_map);

        // Pass 1: fixture missing -> 2 pass, 1 fails and is recorded to failed_file.
        let mut pass1_cfg = default_cfg();
        pass1_cfg.failed_out = Some(failed_file.clone());
        assert_eq!(run_test_spec(&spec, &pass1_cfg), 101);
        let recorded = fs::read_to_string(&failed_file).unwrap();
        assert_eq!(recorded, "needs_workspace_fixture\n");

        // Pass 2: mount fixture and re-run ONLY the recorded failing case.
        fs::write(&fixture_file, "present\n").unwrap();
        let mut pass2_cfg = default_cfg();
        parse_case_lines(&recorded, &mut pass2_cfg.exact_cases);
        assert_eq!(run_test_spec(&spec, &pass2_cfg), 0);

        let log = fs::read_to_string(&counts_file).unwrap();
        let count_of = |name: &str| log.lines().filter(|l| *l == name).count();
        assert_eq!(count_of("passing_one"), 1, "passing_one must not re-run on pass 2");
        assert_eq!(count_of("passing_two"), 1, "passing_two must not re-run on pass 2");
        assert_eq!(count_of("needs_workspace_fixture"), 2, "failed case must re-run on pass 2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fail_fast_and_custom_harness_clear_failed_cases_file() {
        let dir = temp_dir("clear-failed");
        let failed_file = dir.join("failed.cases");
        let bin = compile_test_bin(
            &dir,
            "ff",
            r#"
            #[test]
            fn aaa_fails() { panic!("boom"); }
            #[test]
            fn zzz_skipped() {}
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[], BTreeMap::new());
        let mut cfg = default_cfg();
        cfg.threads = 1;
        cfg.fail_fast = true;
        cfg.failed_out = Some(failed_file.clone());
        assert_eq!(run_test_spec(&spec, &cfg), 101);
        // Because zzz_skipped was skipped by fail-fast, failed_out must be empty
        // so pass-2 runs the entire binary rather than dropping skipped tests.
        assert_eq!(fs::read_to_string(&failed_file).unwrap(), "");
        let _ = fs::remove_dir_all(&dir);
    }
}
