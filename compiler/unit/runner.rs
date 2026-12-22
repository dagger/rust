use crate::json::ActionSpec;
use crate::{PACKAGE_ENV_KEYS_VAR, TOOL_ENV_KEYS_VAR, TOOL_PATHS_VAR};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[repr(C, align(8))]
struct SigInfo {
    si_signo: i32,
    _rest: [u8; 124],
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
    pub retries: usize,
    pub timeout_secs: u64,
    pub slow_timeout_secs: u64,
    pub filter: String,
    pub exact_cases: BTreeSet<String>,
    pub failed_out: Option<PathBuf>,
    pub threads: usize,
    pub fail_fast: bool,
}

fn env_parse<T: FromStr>(key: &str, default: T) -> T {
    env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn resolve_threads(available: usize, env_val: Option<&str>) -> usize {
    env_val
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| available.clamp(1, DEFAULT_MAX_THREADS))
}

fn parse_case_lines(raw: &str, out: &mut BTreeSet<String>) {
    out.extend(raw.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
}

impl RunConfig {
    pub fn from_env() -> Self {
        let mut exact_cases = BTreeSet::new();
        if let Ok(raw) = env::var("UNIT_TEST_CASES") {
            parse_case_lines(&raw, &mut exact_cases);
        }
        if let Some(path) = env::var("UNIT_TEST_CASES_FILE").ok().filter(|p| !p.is_empty()) {
            match fs::read_to_string(&path) {
                Ok(raw) => parse_case_lines(&raw, &mut exact_cases),
                Err(err) => eprintln!("unit: warning: failed to read {path}: {err}"),
            }
        }
        let failed_out = match env::var("UNIT_TEST_FAILED_OUT") {
            Ok(v) if !v.is_empty() => Some(PathBuf::from(v)),
            _ if Path::new("/res").is_dir() => Some(PathBuf::from(DEFAULT_FAILED_OUT_PATH)),
            _ => None,
        };
        let available = thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            retries: env_parse("UNIT_TEST_RETRIES", 0),
            timeout_secs: env_parse("UNIT_TEST_TIMEOUT", 0),
            slow_timeout_secs: env_parse("UNIT_TEST_SLOW_TIMEOUT", DEFAULT_SLOW_TIMEOUT_SECS),
            filter: env::var("UNIT_TEST_FILTER").unwrap_or_default(),
            exact_cases,
            failed_out,
            threads: resolve_threads(available, env::var("UNIT_TEST_THREADS").ok().as_deref()),
            fail_fast: env::var("UNIT_TEST_FAIL_FAST")
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        }
    }
}

fn spec_command(spec: &ActionSpec) -> Command {
    let mut cmd = Command::new(&spec.argv[0]);
    // Clear the container's internal CARGO_TARGET_DIR before applying spec.env so
    // tests see it unset unless explicitly injected (for example via packageEnv).
    cmd.current_dir(&spec.cwd)
        .env_remove("CARGO_TARGET_DIR")
        .envs(&spec.env)
        .env_remove(PACKAGE_ENV_KEYS_VAR)
        .env_remove(TOOL_ENV_KEYS_VAR)
        .env_remove(TOOL_PATHS_VAR);
    cmd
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

// Wait with `WNOWAIT` so the child remains an unreaped zombie; the kernel
// cannot recycle `pid` while we drain pipes or SIGKILL process group `-pid`.
fn wait_for_exit_unreaped(pid: u32, nonblocking: bool) -> io::Result<bool> {
    let flags = WEXITED | WNOWAIT | if nonblocking { WNOHANG } else { 0 };
    loop {
        let mut info = SigInfo { si_signo: 0, _rest: [0; 124] };
        if unsafe { waitid(P_PID, pid, &mut info, flags) } == 0 {
            return Ok(info.si_signo != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub fn run_test_spec(spec: &ActionSpec, cfg: &RunConfig) -> i32 {
    if !should_use_per_test_runner(spec) {
        write_failed_cases(cfg, &[]);
        return run_direct(spec);
    }
    let Some(discovered) = discover_libtest(spec) else {
        write_failed_cases(cfg, &[]);
        return run_direct(spec);
    };

    let extra_args = &spec.argv[1..];
    let show_output = extra_args.iter().any(|a| a == "--nocapture" || a == "--show-output");
    let selection = select_cases(discovered, extra_args, cfg);
    let started = Instant::now();
    let total = selection.to_run.len();
    let slots = if total == 0 {
        let _ = writeln!(io::stdout().lock(), "running 0 tests");
        Vec::new()
    } else {
        let workers = cfg.threads.max(1).min(total);
        let _ = writeln!(
            io::stdout().lock(),
            "running {total} {} ({workers} {})",
            if total == 1 { "test" } else { "tests" },
            if workers == 1 { "worker" } else { "workers" }
        );
        execute_pool(spec, &selection.to_run, workers, cfg, show_output)
    };
    let (mut passed, mut flaky, mut skipped_fail_fast) = (0, 0, 0);
    let mut failed_cases = Vec::new();
    for slot in slots {
        match slot {
            None => skipped_fail_fast += 1,
            Some(res) => match res.status {
                CaseStatus::Passed => {
                    passed += 1;
                    flaky += usize::from(res.attempts > 1);
                }
                CaseStatus::Failed { .. } | CaseStatus::TimedOut => failed_cases.push(res),
            },
        }
    }

    // Leave `failed_out` empty on fail-fast so a pass-2 rerun never drops skipped tests.
    if failed_cases.is_empty() || skipped_fail_fast > 0 {
        write_failed_cases(cfg, &[]);
    } else {
        let names: Vec<&str> = failed_cases.iter().map(|c| c.name.as_str()).collect();
        write_failed_cases(cfg, &names);
    }

    Summary {
        passed,
        flaky,
        ignored: selection.ignored,
        filtered_out: selection.filtered_out,
        skipped_fail_fast,
        elapsed: started.elapsed(),
    }
    .print(&failed_cases, cfg);

    if failed_cases.is_empty() { 0 } else { 101 }
}

struct Selection {
    to_run: Vec<String>,
    ignored: usize,
    filtered_out: usize,
}

fn select_cases(discovered: Discovered, extra_args: &[String], cfg: &RunConfig) -> Selection {
    let want_ignored = extra_args.iter().any(|a| a == "--ignored");
    let include_ignored = extra_args.iter().any(|a| a == "--include-ignored");
    let mut sel = Selection { to_run: Vec::new(), ignored: 0, filtered_out: 0 };

    for name in discovered.tests {
        if (!cfg.exact_cases.is_empty() && !cfg.exact_cases.contains(&name))
            || (!cfg.filter.is_empty() && !name.contains(&cfg.filter))
        {
            sel.filtered_out += 1;
            continue;
        }
        let is_ignored = discovered.ignored.contains(&name);
        if want_ignored {
            if is_ignored { sel.to_run.push(name); } else { sel.filtered_out += 1; }
        } else if include_ignored || !is_ignored {
            sel.to_run.push(name);
        } else {
            sel.ignored += 1;
        }
    }
    sel
}

fn execute_pool(
    spec: &ActionSpec,
    to_run: &[String],
    workers: usize,
    cfg: &RunConfig,
    show_output: bool,
) -> Vec<Option<TestResult>> {
    let total = to_run.len();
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
                let res = run_test_with_retries(spec, &to_run[idx], cfg);
                if !matches!(res.status, CaseStatus::Passed) {
                    stop_flag.store(true, Ordering::Relaxed);
                }
                {
                    let _guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    print_case_line(&res, cfg, show_output);
                }
                results.lock().unwrap_or_else(|e| e.into_inner())[idx] = Some(res);
            });
        }
    });

    results.into_inner().unwrap_or_else(|e| e.into_inner())
}

fn should_use_per_test_runner(spec: &ActionSpec) -> bool {
    spec.kind == "run"
        && !spec.argv.is_empty()
        && !spec.argv[1..].iter().any(|arg| {
            matches!(arg.as_str(), "--list" | "--exact" | "--help" | "-h" | "--test-threads")
                || arg.starts_with("--test-threads=")
        })
}

fn run_direct(spec: &ActionSpec) -> i32 {
    if spec.argv.is_empty() {
        return 1;
    }
    spec_command(spec)
        .args(&spec.argv[1..])
        .status()
        .map_or(1, status_to_code)
}

struct Discovered {
    tests: Vec<String>,
    ignored: BTreeSet<String>,
}

fn discover_libtest(spec: &ActionSpec) -> Option<Discovered> {
    let base_args: Vec<&str> = spec.argv[1..]
        .iter()
        .map(String::as_str)
        .filter(|a| !matches!(*a, "--ignored" | "--include-ignored" | "--nocapture" | "--show-output"))
        .collect();

    let list_with = |flags: &[&str]| -> Option<Vec<String>> {
        let out = spec_command(spec)
            .args(&base_args)
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| parse_terse_list(&String::from_utf8_lossy(&out.stdout)))?
    };

    let tests = list_with(&["--list", "--format", "terse"])?;
    let ignored = if tests.is_empty() {
        BTreeSet::new()
    } else {
        list_with(&["--list", "--ignored", "--format", "terse"])
            .unwrap_or_default()
            .into_iter()
            .collect()
    };
    Some(Discovered { tests, ignored })
}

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
        } else if line.strip_suffix(": benchmark").filter(|n| !n.is_empty()).is_none() {
            return None;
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
    let mut attempt = 1;
    loop {
        let mut res = run_single_attempt(spec, name, cfg);
        res.attempts = attempt;
        if matches!(res.status, CaseStatus::Passed) || attempt >= max_attempts {
            return res;
        }
        attempt += 1;
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> (mpsc::Receiver<Vec<u8>>, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = pipe {
            let _ = r.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    (rx, handle)
}

fn wait_child_unreaped(pid_u32: u32, deadline: Option<Instant>) -> (bool, bool) {
    let Some(dl) = deadline else {
        return (false, wait_for_exit_unreaped(pid_u32, false).is_ok());
    };
    let mut sleep_ms = 1;
    loop {
        match wait_for_exit_unreaped(pid_u32, true) {
            Ok(true) => return (false, true),
            Ok(false) if Instant::now() >= dl => {
                kill_pgid(pid_u32 as i32);
                return (true, true);
            }
            Ok(false) => {
                thread::sleep(Duration::from_millis(sleep_ms));
                sleep_ms = (sleep_ms * 2).min(5);
            }
            Err(_) => return (false, false),
        }
    }
}

fn drain_and_reap(
    child: &mut Child,
    pid: i32,
    timed_out: bool,
    waited_unreaped: bool,
    out_rx: mpsc::Receiver<Vec<u8>>,
    err_rx: mpsc::Receiver<Vec<u8>>,
) -> (Option<ExitStatus>, Vec<u8>, Vec<u8>) {
    if !waited_unreaped {
        // Fallback when waitid is unavailable: reap directly and never kill(-pid) post-reap.
        let exit_status = child.wait().ok();
        return (exit_status, out_rx.recv().unwrap_or_default(), err_rx.recv().unwrap_or_default());
    }
    let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
    let mut pgid_killed = timed_out;
    let mut drain_pipe = |rx: mpsc::Receiver<Vec<u8>>| -> Vec<u8> {
        let rem = drain_deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(rem).unwrap_or_else(|_| {
            if !pgid_killed {
                kill_pgid(pid);
                pgid_killed = true;
            }
            rx.recv().unwrap_or_default()
        })
    };
    let stdout = drain_pipe(out_rx);
    let stderr = drain_pipe(err_rx);
    (child.wait().ok(), stdout, stderr)
}

fn run_single_attempt(spec: &ActionSpec, name: &str, cfg: &RunConfig) -> TestResult {
    let mut cmd = spec_command(spec);
    cmd.args(&spec.argv[1..]).arg("--exact").arg(name);
    if !spec.argv[1..].iter().any(|a| a == "--nocapture") {
        cmd.arg("--nocapture");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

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
                status: CaseStatus::Failed { code: Some(1), signal: None },
                elapsed: started.elapsed(),
                attempts: 1,
                stdout: Vec::new(),
                stderr: format!("failed to spawn test binary: {err}\n").into_bytes(),
            };
        }
    };
    let pid_u32 = child.id();
    let (out_rx, out_handle) = spawn_pipe_reader(child.stdout.take());
    let (err_rx, err_handle) = spawn_pipe_reader(child.stderr.take());

    let deadline = (cfg.timeout_secs > 0).then(|| started + Duration::from_secs(cfg.timeout_secs));
    let (timed_out, waited_unreaped) = wait_child_unreaped(pid_u32, deadline);
    let (exit_status, stdout, stderr) =
        drain_and_reap(&mut child, pid_u32 as i32, timed_out, waited_unreaped, out_rx, err_rx);
    let _ = out_handle.join();
    let _ = err_handle.join();

    let status = if timed_out {
        CaseStatus::TimedOut
    } else if let Some(st) = exit_status {
        if st.success() {
            CaseStatus::Passed
        } else {
            CaseStatus::Failed { code: st.code(), signal: st.signal() }
        }
    } else {
        CaseStatus::Failed { code: Some(1), signal: None }
    };

    TestResult { name: name.to_string(), status, elapsed: started.elapsed(), attempts: 1, stdout, stderr }
}

fn write_output_block(out: &mut impl Write, bytes: &[u8]) {
    if !bytes.is_empty() {
        let _ = out.write_all(bytes);
        if !bytes.ends_with(b"\n") {
            let _ = writeln!(out);
        }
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
            let max = cfg.retries.saturating_add(1);
            let _ = writeln!(out, "   FLAKY [{ms:>6}ms] {} (passed on attempt {}/{max}){slow_tag}", res.name, res.attempts);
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
            let _ = writeln!(out, " TIMEOUT [{ms:>6}ms] {} (exceeded {}s)", res.name, cfg.timeout_secs);
        }
    }
    if show_output && matches!(res.status, CaseStatus::Passed) {
        write_output_block(&mut out, &res.stdout);
        write_output_block(&mut out, &res.stderr);
    }
    let _ = out.flush();
}

struct Summary {
    passed: usize,
    flaky: usize,
    ignored: usize,
    filtered_out: usize,
    skipped_fail_fast: usize,
    elapsed: Duration,
}

impl Summary {
    fn print(&self, failed_cases: &[TestResult], cfg: &RunConfig) {
        let mut out = io::stdout().lock();
        if !failed_cases.is_empty() {
            let _ = writeln!(out, "\nfailures:\n");
            for case in failed_cases {
                let _ = writeln!(out, "---- {} ----", case.name);
                match &case.status {
                    CaseStatus::TimedOut => {
                        let _ = writeln!(out, "timed out after {}s (killed process group)", cfg.timeout_secs);
                    }
                    CaseStatus::Failed { code, signal } => {
                        if let Some(sig) = signal {
                            let _ = writeln!(out, "terminated by signal {sig} ({})", signal_name(*sig));
                        } else if let Some(c) = code {
                            let _ = writeln!(out, "exited with status {c}");
                        }
                    }
                    CaseStatus::Passed => {}
                }
                write_output_block(&mut out, &case.stdout);
                write_output_block(&mut out, &case.stderr);
                let _ = writeln!(out);
            }
            let _ = writeln!(out, "failures:");
            for case in failed_cases {
                let _ = writeln!(out, "    {}", case.name);
            }
        }

        let verdict = if failed_cases.is_empty() { "ok" } else { "FAILED" };
        let flaky_note = if self.flaky > 0 { format!(" ({} flaky)", self.flaky) } else { String::new() };
        let skipped_note = if self.skipped_fail_fast > 0 {
            format!("; {} skipped (fail-fast)", self.skipped_fail_fast)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "\ntest result: {verdict}. {} passed{flaky_note}; {} failed; {} ignored; 0 measured; {} filtered out{skipped_note}; finished in {:.2}s",
            self.passed,
            failed_cases.len(),
            self.ignored,
            self.filtered_out,
            self.elapsed.as_secs_f64()
        );
        let _ = out.flush();
    }
}

fn status_to_code(st: ExitStatus) -> i32 {
    st.code().or_else(|| st.signal().map(|s| 128 + s)).unwrap_or(1)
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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = env::temp_dir().join(format!("unit-runner-test-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn compile_test_bin(dir: &Path, name: &str, src: &str, libtest: bool) -> PathBuf {
        let (rs, bin) = (dir.join(format!("{name}.rs")), dir.join(name));
        fs::write(&rs, src).unwrap();
        let mut cmd = Command::new("rustc");
        cmd.arg("--edition=2021");
        if libtest {
            cmd.arg("--test");
        }
        assert!(cmd.arg(&rs).arg("-o").arg(&bin).status().unwrap().success(), "rustc failed for {name}");
        bin
    }

    fn make_spec(bin: &Path, kind: &str, env_pairs: &[(&str, &Path)]) -> ActionSpec {
        ActionSpec {
            argv: vec![bin.to_string_lossy().into_owned()],
            cwd: bin.parent().unwrap().to_string_lossy().into_owned(),
            env: env_pairs.iter().map(|(k, p)| ((*k).to_string(), p.to_string_lossy().into_owned())).collect::<BTreeMap<_, _>>(),
            kind: kind.to_string(),
        }
    }

    fn is_process_alive(pid: i32) -> bool {
        if unsafe { kill(pid, 0) } != 0 {
            return false;
        }
        // Under a non-reaping PID 1, a SIGKILLed orphan stays a zombie ('Z')
        // in the PID table so `kill(pid, 0)` still returns 0.
        !fs::read_to_string(format!("/proc/{pid}/status"))
            .is_ok_and(|s| s.lines().any(|l| l.starts_with("State:\tZ")))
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
        let dir = TempDir::new("isolation");
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        let bin = compile_test_bin(
            dir.path(),
            "iso",
            r#"
            #[test] fn mutator_env_and_cwd() {
                std::env::set_var("LEAKED_VAR", "poison");
                std::env::set_current_dir("sub").unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            #[test] fn reader_sees_clean_state() {
                std::thread::sleep(std::time::Duration::from_millis(10));
                assert!(std::env::var("LEAKED_VAR").is_err(), "env leaked across tests");
                assert!(!std::env::current_dir().unwrap().ends_with("sub"), "cwd leaked across tests");
            }
            "#,
            true,
        );
        assert_eq!(run_test_spec(&make_spec(&bin, "run", &[]), &default_cfg()), 0);
    }

    #[test]
    fn abort_in_one_test_does_not_kill_siblings() {
        let dir = TempDir::new("abort");
        let marker = dir.path().join("sibling_ran");
        let bin = compile_test_bin(
            dir.path(),
            "ab",
            r#"
            #[test] fn crashes_with_abort() { std::process::abort(); }
            #[test] fn sibling_still_runs() {
                std::fs::write(std::env::var("SIBLING_MARKER").unwrap(), "ok").unwrap();
            }
            "#,
            true,
        );
        let cfg = RunConfig { threads: 1, ..default_cfg() };
        assert_eq!(run_test_spec(&make_spec(&bin, "run", &[("SIBLING_MARKER", &marker)]), &cfg), 101);
        assert_eq!(fs::read_to_string(&marker).unwrap(), "ok");
    }

    #[test]
    fn timeout_kills_process_group_and_reaps_orphan_child() {
        let dir = TempDir::new("timeout");
        let pidfile = dir.path().join("orphan.pid");
        let bin = compile_test_bin(
            dir.path(),
            "hang",
            r#"
            #[test] fn hangs_with_orphan() {
                let child = std::process::Command::new("sleep").arg("300").spawn().unwrap();
                std::fs::write(std::env::var("ORPHAN_PIDFILE").unwrap(), child.id().to_string()).unwrap();
                loop { std::thread::sleep(std::time::Duration::from_secs(60)); }
            }
            "#,
            true,
        );
        let cfg = RunConfig { timeout_secs: 1, ..default_cfg() };
        let t0 = Instant::now();
        assert_eq!(run_test_spec(&make_spec(&bin, "run", &[("ORPHAN_PIDFILE", &pidfile)]), &cfg), 101);
        assert!(t0.elapsed() < Duration::from_secs(5), "timeout took too long: {:?}", t0.elapsed());

        let orphan_pid: i32 = fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(!is_process_alive(orphan_pid), "orphan child {orphan_pid} survived process-group kill");
    }

    #[test]
    fn retries_only_failing_test_without_rerunning_passing_sibling() {
        let dir = TempDir::new("flaky");
        let (flaky_file, stable_file) = (dir.path().join("flaky_count"), dir.path().join("stable_count"));
        let bin = compile_test_bin(
            dir.path(),
            "flk",
            r#"
            fn bump(var: &str) -> usize {
                let p = std::env::var(var).unwrap();
                let n: usize = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
                std::fs::write(&p, n.to_string()).unwrap();
                n
            }
            #[test] fn flaky_passes_on_second_try() {
                let n = bump("FLAKY_FILE");
                assert!(n >= 2, "intentional flake on attempt {n}");
            }
            #[test] fn stable_runs_once() { bump("STABLE_FILE"); }
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[("FLAKY_FILE", &flaky_file), ("STABLE_FILE", &stable_file)]);
        assert_eq!(run_test_spec(&spec, &RunConfig { retries: 2, ..default_cfg() }), 0);
        assert_eq!(fs::read_to_string(&flaky_file).unwrap().trim(), "2");
        assert_eq!(fs::read_to_string(&stable_file).unwrap().trim(), "1");
    }

    #[test]
    fn custom_harness_kind_runs_directly_once() {
        let dir = TempDir::new("custom");
        let count_file = dir.path().join("count");
        let bin = compile_test_bin(
            dir.path(),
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
        assert_eq!(run_test_spec(&make_spec(&bin, "run-custom", &[("COUNT_FILE", &count_file)]), &default_cfg()), 0);
        assert_eq!(fs::read_to_string(&count_file).unwrap().trim(), "1");
    }

    #[test]
    fn ignored_tests_are_skipped_by_default_and_filter_works() {
        let dir = TempDir::new("ignored");
        let bin = compile_test_bin(
            dir.path(),
            "ign",
            r#"
            #[test] fn alpha_ok() {}
            #[test] fn beta_fails() { panic!("boom"); }
            #[test] #[ignore] fn gamma_ignored() { panic!("must not run"); }
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[]);
        assert_eq!(run_test_spec(&spec, &RunConfig { filter: "alpha".into(), ..default_cfg() }), 0);
        assert_eq!(run_test_spec(&spec, &RunConfig { filter: "gamma".into(), ..default_cfg() }), 0);
    }

    #[test]
    fn large_output_does_not_deadlock_pipes() {
        let dir = TempDir::new("bigout");
        let bin = compile_test_bin(
            dir.path(),
            "big",
            r#"
            #[test] fn emits_512k_stdout_and_stderr() {
                let chunk = "x".repeat(4096);
                for _ in 0..64 { println!("{chunk}"); eprintln!("{chunk}"); }
            }
            "#,
            true,
        );
        assert_eq!(run_test_spec(&make_spec(&bin, "run", &[]), &default_cfg()), 0);
    }

    #[test]
    fn leaked_background_child_holding_stdout_does_not_hang() {
        let dir = TempDir::new("leakfd");
        let pidfile = dir.path().join("leaked.pid");
        let bin = compile_test_bin(
            dir.path(),
            "leak",
            r#"
            #[test] fn spawns_sleep_and_returns_ok() {
                let child = std::process::Command::new("sleep").arg("300").spawn().unwrap();
                std::fs::write(std::env::var("LEAK_PIDFILE").unwrap(), child.id().to_string()).unwrap();
            }
            "#,
            true,
        );
        let t0 = Instant::now();
        assert_eq!(run_test_spec(&make_spec(&bin, "run", &[("LEAK_PIDFILE", &pidfile)]), &default_cfg()), 0);
        assert!(t0.elapsed() < Duration::from_secs(3), "hung waiting on leaked child: {:?}", t0.elapsed());

        let leaked_pid: i32 = fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(!is_process_alive(leaked_pid), "leaked child {leaked_pid} still alive");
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
        let dir = TempDir::new("failed-cases");
        let (counts_file, failed_file, fixture_file) = (
            dir.path().join("counts.log"),
            dir.path().join("failed.cases"),
            dir.path().join("workspace.fixture"),
        );
        let bin = compile_test_bin(
            dir.path(),
            "partial",
            r#"
            fn record(name: &str) {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().create(true).append(true)
                    .open(std::env::var("COUNTS_FILE").unwrap()).unwrap();
                f.write_all(format!("{name}\n").as_bytes()).unwrap();
            }
            #[test] fn passing_one() { record("passing_one"); }
            #[test] fn passing_two() { record("passing_two"); }
            #[test] fn needs_workspace_fixture() {
                record("needs_workspace_fixture");
                let body = std::fs::read_to_string(std::env::var("FIXTURE_FILE").unwrap())
                    .expect("missing workspace fixture");
                assert_eq!(body.trim(), "present");
            }
            "#,
            true,
        );
        let spec = make_spec(&bin, "run", &[("COUNTS_FILE", &counts_file), ("FIXTURE_FILE", &fixture_file)]);

        assert_eq!(run_test_spec(&spec, &RunConfig { failed_out: Some(failed_file.clone()), ..default_cfg() }), 101);
        let recorded = fs::read_to_string(&failed_file).unwrap();
        assert_eq!(recorded, "needs_workspace_fixture\n");

        fs::write(&fixture_file, "present\n").unwrap();
        let mut pass2_cfg = default_cfg();
        parse_case_lines(&recorded, &mut pass2_cfg.exact_cases);
        assert_eq!(run_test_spec(&spec, &pass2_cfg), 0);

        let log = fs::read_to_string(&counts_file).unwrap();
        let count_of = |name: &str| log.lines().filter(|l| *l == name).count();
        assert_eq!(count_of("passing_one"), 1, "passing_one must not re-run on pass 2");
        assert_eq!(count_of("passing_two"), 1, "passing_two must not re-run on pass 2");
        assert_eq!(count_of("needs_workspace_fixture"), 2, "failed case must re-run on pass 2");
    }

    #[test]
    fn fail_fast_and_custom_harness_clear_failed_cases_file() {
        let dir = TempDir::new("clear-failed");
        let failed_file = dir.path().join("failed.cases");
        let bin = compile_test_bin(
            dir.path(),
            "ff",
            r#"
            #[test] fn aaa_fails() { panic!("boom"); }
            #[test] fn zzz_skipped() {}
            "#,
            true,
        );
        let cfg = RunConfig {
            threads: 1,
            fail_fast: true,
            failed_out: Some(failed_file.clone()),
            ..default_cfg()
        };
        assert_eq!(run_test_spec(&make_spec(&bin, "run", &[]), &cfg), 101);
        assert_eq!(fs::read_to_string(&failed_file).unwrap(), "");
    }

    #[test]
    fn spec_command_clears_inherited_cargo_target_dir_unless_in_spec_env() {
        let dir = TempDir::new("cargo-target-dir");
        let bin = compile_test_bin(
            dir.path(),
            "ctd",
            r#"
            #[test] fn check_env() {
                let want = std::env::var("WANT_CTD").unwrap();
                let got = std::env::var("CARGO_TARGET_DIR").ok();
                if want.is_empty() {
                    assert_eq!(got, None, "CARGO_TARGET_DIR leaked into test binary");
                } else {
                    assert_eq!(got.as_deref(), Some(want.as_str()));
                }
            }
            "#,
            true,
        );
        // Simulate container environment setting CARGO_TARGET_DIR=/t while running spec_command.
        let prev = env::var_os("CARGO_TARGET_DIR");
        env::set_var("CARGO_TARGET_DIR", "/t");

        let mut spec_unset = make_spec(&bin, "run", &[]);
        spec_unset.env.insert("WANT_CTD".into(), String::new());
        let code_unset = run_test_spec(&spec_unset, &default_cfg());

        let mut spec_override = make_spec(&bin, "run", &[]);
        spec_override.env.insert("CARGO_TARGET_DIR".into(), "/custom/target".into());
        spec_override.env.insert("WANT_CTD".into(), "/custom/target".into());
        let code_override = run_test_spec(&spec_override, &default_cfg());

        match prev {
            Some(v) => env::set_var("CARGO_TARGET_DIR", v),
            None => env::remove_var("CARGO_TARGET_DIR"),
        }
        assert_eq!(code_unset, 0, "inherited CARGO_TARGET_DIR=/t must not leak");
        assert_eq!(code_override, 0, "explicit CARGO_TARGET_DIR in spec.env must be honored");
    }
}
