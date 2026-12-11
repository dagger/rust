use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_OUT: &str = "/home/dagger/dagger-rust/bench/results/gates-m0.json";
const DEFAULT_FASTC_BIN: &str = "/home/dagger/dagger-rust/crates/fastc/target/release/fastc";
const REPO_ROOT_DIR: &str = "/tmp/fastc-bench-repos";
const WORK_ROOT_DIR: &str = "/tmp/fastc-bench-work";
const CORPUS_ROOT_DIR: &str = "/tmp/fastc-bench-corpus";

#[derive(Clone, Debug)]
struct Cli {
    targets: Vec<String>,
    out: PathBuf,
    fastc_bin: PathBuf,
    baselines_only: bool,
    include_o2: bool,
    skip_tests: bool,
    skip_mode_a: bool,
    warm_rounds: usize,
    runtime_runs: usize,
}

impl Cli {
    fn parse() -> Result<Self, String> {
        let mut cli = Self {
            targets: vec!["ripgrep".into(), "fd".into()],
            out: PathBuf::from(DEFAULT_OUT),
            fastc_bin: PathBuf::from(DEFAULT_FASTC_BIN),
            baselines_only: false,
            include_o2: false,
            skip_tests: false,
            skip_mode_a: false,
            warm_rounds: 3,
            runtime_runs: 5,
        };
        let args: Vec<String> = env::args().skip(1).collect();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--targets" => {
                    i += 1;
                    let val = args.get(i).ok_or("--targets requires a value")?;
                    cli.targets = val
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                "--out" => {
                    i += 1;
                    let val = args.get(i).ok_or("--out requires a value")?;
                    cli.out = PathBuf::from(val);
                }
                "--fastc-bin" => {
                    i += 1;
                    let val = args.get(i).ok_or("--fastc-bin requires a value")?;
                    cli.fastc_bin = PathBuf::from(val);
                }
                "--baselines-only" => cli.baselines_only = true,
                "--include-o2" => cli.include_o2 = true,
                "--skip-tests" => cli.skip_tests = true,
                "--skip-mode-a" => cli.skip_mode_a = true,
                "--warm-rounds" => {
                    i += 1;
                    let val = args.get(i).ok_or("--warm-rounds requires a value")?;
                    cli.warm_rounds = val.parse().map_err(|_| "invalid --warm-rounds")?;
                }
                "--runtime-runs" => {
                    i += 1;
                    let val = args.get(i).ok_or("--runtime-runs requires a value")?;
                    cli.runtime_runs = val.parse().map_err(|_| "invalid --runtime-runs")?;
                }
                "--help" | "-h" => {
                    println!(
                        "fastc-gates: Milestone 0 4-way benchmark & Go/No-Go gate runner\n\
                         Options:\n  \
                         --targets ripgrep,fd[,hk]\n  \
                         --out <path>\n  \
                         --fastc-bin <path>\n  \
                         --baselines-only\n  \
                         --include-o2\n  \
                         --skip-tests\n  \
                         --skip-mode-a\n  \
                         --warm-rounds <N> (default 3)\n  \
                         --runtime-runs <N> (default 5)"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
            i += 1;
        }
        if cli.targets.is_empty() {
            return Err("no targets specified".into());
        }
        Ok(cli)
    }
}

#[derive(Clone, Debug)]
struct EditAnchor {
    rel_path: &'static str,
    needle: &'static str,
    label: &'static str,
}

#[derive(Clone, Debug)]
struct TargetSpec {
    name: &'static str,
    repo_url: &'static str,
    pinned_rev: &'static str,
    local_candidates: &'static [&'static str],
    bin_name: &'static str,
    /// True if the repo's Cargo.toml sets [profile.release] lto = true / cgu = 1
    overrides_release_lto_fat: bool,
    private_edit: EditAnchor,
    generic_edit: EditAnchor,
    test_args: &'static [&'static str],
}

fn target_spec(name: &str) -> Result<TargetSpec, String> {
    match name {
        "ripgrep" => Ok(TargetSpec {
            name: "ripgrep",
            repo_url: "https://github.com/BurntSushi/ripgrep",
            pinned_rev: "6892bc2b7efe5909cbbeec8f757ed2c4c76b1d30",
            local_candidates: &[
                "/tmp/dagger-rust-release.SwOpHG/projects/ripgrep",
                "/home/dagger/.cache/dagger-rust-bench/ripgrep",
            ],
            bin_name: "rg",
            overrides_release_lto_fat: false,
            private_edit: EditAnchor {
                rel_path: "crates/core/main.rs",
                needle: "fn eprint_nothing_searched() {",
                label: "crates/core/main.rs (private fn)",
            },
            generic_edit: EditAnchor {
                rel_path: "crates/searcher/src/searcher/mod.rs",
                needle: "let path = path.as_ref();",
                label: "crates/searcher (generic search_path<P,M,S>)",
            },
            test_args: &["--workspace"],
        }),
        "fd" => Ok(TargetSpec {
            name: "fd",
            repo_url: "https://github.com/sharkdp/fd",
            pinned_rev: "240f5f872a41bc4d4685d033fc0bc480fbf2bd4d",
            local_candidates: &[
                "/home/dagger/.cache/dagger-rust-bench/fd",
                "/tmp/dagger-rust-release.SwOpHG/projects/fd",
            ],
            bin_name: "fd",
            overrides_release_lto_fat: true,
            private_edit: EditAnchor {
                rel_path: "src/main.rs",
                needle: "fn check_path_separator_length(path_separator: Option<&str>) -> Result<()> {",
                label: "src/main.rs (private fn)",
            },
            generic_edit: EditAnchor {
                rel_path: "src/walk.rs",
                needle: "let config = &state.config;",
                label: "src/walk.rs (generic ReceiverBuffer<W>::new)",
            },
            test_args: &[],
        }),
        "hk" => Ok(TargetSpec {
            name: "hk",
            repo_url: "https://github.com/jdx/hk",
            pinned_rev: "93ac7a2873333b861b6225a39785f893168aeaf5",
            local_candidates: &["/home/dagger/.cache/dagger-rust-bench/hk"],
            bin_name: "hk",
            overrides_release_lto_fat: false,
            private_edit: EditAnchor {
                rel_path: "src/main.rs",
                needle: "fn runtime_worker_threads(available_parallelism: usize) -> usize {",
                label: "src/main.rs (private fn)",
            },
            generic_edit: EditAnchor {
                rel_path: "src/hash.rs",
                needle: "let mut s = SipHasher::new();",
                label: "src/hash.rs (generic hash_to_str<T: Hash>)",
            },
            test_args: &["--lib"],
        }),
        other => Err(format!("unsupported target: {other} (expected ripgrep, fd, hk)")),
    }
}

#[derive(Clone, Debug)]
struct BuildVariantResult {
    id: String,
    label: String,
    command_desc: String,
    ok: bool,
    error: Option<String>,
    cold_s: f64,
    noop_s: f64,
    warm_private_median_s: f64,
    warm_private_samples_s: Vec<f64>,
    warm_generic_median_s: f64,
    warm_generic_samples_s: Vec<f64>,
    stripped_bytes: Option<u64>,
    bin_copy_path: Option<PathBuf>,
    notes: Option<String>,
}

#[derive(Clone, Debug)]
struct RuntimeWorkloadResult {
    workload: String,
    variant_id: String,
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    samples_ms: Vec<f64>,
    match_count: u64,
    delta_pct_vs_stock_thinlto: Option<f64>,
    parity_ok: bool,
}

#[derive(Clone, Debug)]
struct TestSafetyResult {
    variant_id: String,
    passed: bool,
    duration_s: f64,
    thinlto_entries_created: Option<usize>,
    output_tail: String,
}

#[derive(Clone, Debug)]
struct TmpfsProbeResult {
    available: bool,
    disk_warm_dev_median_s: Option<f64>,
    tmpfs_warm_dev_median_s: Option<f64>,
    delta_ms: Option<f64>,
}

#[derive(Clone, Debug)]
struct TargetReport {
    target: String,
    commit: String,
    source_origin: String,
    private_edit_label: String,
    generic_edit_label: String,
    variants: Vec<BuildVariantResult>,
    runtime: Vec<RuntimeWorkloadResult>,
    tests: Vec<TestSafetyResult>,
    tmpfs_probe: Option<TmpfsProbeResult>,
    gate_0_1_pass: Option<bool>,
    gate_0_1_active_prelink: Option<String>,
    gate_0_1_reasons: Vec<String>,
    gate_0_2_pass: Option<bool>,
    gate_0_2_reasons: Vec<String>,
}

#[derive(Clone, Debug)]
struct HostInfo {
    rustc_vv: String,
    cpus: usize,
    loadavg: String,
    timestamp_unix: u64,
    sccache_path: Option<String>,
    corgi_path: Option<String>,
    fastc_bin: String,
    fastc_available: bool,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("[fastc-gates] ERROR: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse()?;
    let fastc_available = !cli.baselines_only && cli.fastc_bin.is_file();
    let host = collect_host_info(&cli.fastc_bin, fastc_available);

    println!("=== fastc Milestone 0 Gate Suite ===");
    println!("Targets: {:?}", cli.targets);
    println!("CPUs: {} | Load: {}", host.cpus, host.loadavg);
    println!(
        "fastc: {} (available={})",
        host.fastc_bin, host.fastc_available
    );
    println!(
        "sccache: {:?} | corgi: {:?}",
        host.sccache_path, host.corgi_path
    );
    if !cli.baselines_only && !fastc_available {
        println!(
            "[warn] fastc binary not found at {} — running baselines only!",
            cli.fastc_bin.display()
        );
    }

    fs::create_dir_all(REPO_ROOT_DIR).map_err(|e| format!("mkdir {REPO_ROOT_DIR}: {e}"))?;
    fs::create_dir_all(WORK_ROOT_DIR).map_err(|e| format!("mkdir {WORK_ROOT_DIR}: {e}"))?;
    fs::create_dir_all(CORPUS_ROOT_DIR).map_err(|e| format!("mkdir {CORPUS_ROOT_DIR}: {e}"))?;

    let mut reports = Vec::new();
    for target_name in &cli.targets {
        let spec = target_spec(target_name)?;
        let report = run_target(&spec, &cli, &host)?;
        reports.push(report);
    }

    if let Some(parent) = cli.out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let json = serialize_report_json(&host, &reports);
    fs::write(&cli.out, &json).map_err(|e| format!("write {}: {e}", cli.out.display()))?;
    println!("\nWrote JSON report to {}", cli.out.display());

    print_markdown_summary(&host, &reports);
    Ok(())
}

fn collect_host_info(fastc_bin: &Path, fastc_available: bool) -> HostInfo {
    let rustc_vv = Command::new("rustc")
        .arg("-Vv")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into());
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let loadavg = fs::read_to_string("/proc/loadavg")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string();
    let timestamp_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    HostInfo {
        rustc_vv,
        cpus,
        loadavg,
        timestamp_unix,
        sccache_path: which_bin("sccache"),
        corgi_path: which_bin("corgi"),
        fastc_bin: fastc_bin.display().to_string(),
        fastc_available,
    }
}

fn which_bin(name: &str) -> Option<String> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand.display().to_string());
        }
    }
    None
}

fn prepare_repo(spec: &TargetSpec) -> Result<(PathBuf, String, String), String> {
    let dest = PathBuf::from(REPO_ROOT_DIR).join(spec.name);
    let origin;
    let mut commit = spec.pinned_rev.to_string();

    let mut found_local: Option<PathBuf> = None;
    for cand in spec.local_candidates {
        let p = Path::new(cand);
        if p.join("Cargo.toml").is_file() {
            found_local = Some(p.to_path_buf());
            break;
        }
    }

    if dest.exists() {
        let _ = fs::remove_dir_all(&dest);
    }
    fs::create_dir_all(&dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;

    if let Some(local) = found_local {
        origin = format!("local:{}", local.display());
        if let Ok(out) = Command::new("git")
            .args(["-C", &local.display().to_string(), "rev-parse", "HEAD"])
            .output()
        {
            if out.status.success() {
                commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
            }
        }
        println!(
            "[prep] {} <- {} ({})",
            spec.name,
            local.display(),
            &commit[..commit.len().min(12)]
        );
        // Clean export via git archive so no target/ or dirty artifacts leak in.
        let mut archive = Command::new("git")
            .args(["-C", &local.display().to_string(), "archive", "HEAD"])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git archive {}: {e}", local.display()))?;
        let archive_stdout = archive.stdout.take().ok_or("no stdout from git archive")?;
        let tar_status = Command::new("tar")
            .args(["-x", "-C", &dest.display().to_string()])
            .stdin(Stdio::from(archive_stdout))
            .status()
            .map_err(|e| format!("tar extract: {e}"))?;
        let arc_status = archive.wait().map_err(|e| format!("wait git archive: {e}"))?;
        if !arc_status.success() || !tar_status.success() {
            return Err(format!("failed to export clean tree from {}", local.display()));
        }
    } else {
        origin = format!("git:{}", spec.repo_url);
        println!(
            "[prep] cloning {} @ {} into {}",
            spec.repo_url,
            &spec.pinned_rev[..12],
            dest.display()
        );
        run_checked("git", &["init", "--quiet", &dest.display().to_string()], None)?;
        run_checked(
            "git",
            &[
                "-C",
                &dest.display().to_string(),
                "fetch",
                "--quiet",
                "--depth",
                "1",
                spec.repo_url,
                spec.pinned_rev,
            ],
            None,
        )?;
        run_checked(
            "git",
            &["-C", &dest.display().to_string(), "checkout", "--quiet", "FETCH_HEAD"],
            None,
        )?;
    }

    // Verify edit anchors exist before running anything.
    for anchor in [&spec.private_edit, &spec.generic_edit] {
        let p = dest.join(anchor.rel_path);
        let content = fs::read_to_string(&p)
            .map_err(|e| format!("read anchor {}: {e}", p.display()))?;
        let count = content.matches(anchor.needle).count();
        if count != 1 {
            return Err(format!(
                "anchor '{}' in {} matched {} times (expected 1)",
                anchor.needle,
                p.display(),
                count
            ));
        }
    }

    // Pre-fetch dependencies outside timing so all timed builds use --offline.
    println!("[prep] cargo fetch --locked in {}", dest.display());
    run_checked("cargo", &["fetch", "--locked"], Some(&dest))?;

    Ok((dest, commit, origin))
}

fn run_checked(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<(), String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().map_err(|e| format!("spawn {program}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{} {:?} failed (code {:?}):\n{}",
            program,
            args,
            out.status.code(),
            tail_str(&String::from_utf8_lossy(&out.stderr), 30)
        ));
    }
    Ok(())
}

fn ensure_rg_corpus() -> Result<PathBuf, String> {
    let dir = PathBuf::from(CORPUS_ROOT_DIR).join("rg-corpus");
    let sentinel = dir.join(".ready_v1");
    if sentinel.is_file() {
        return Ok(dir);
    }
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    println!("[corpus] generating ~160 MB deterministic ripgrep corpus in {} ...", dir.display());

    // 160 files * ~1 MB each = ~160 MB.
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let next_u64 = |s: &mut u64| -> u64 {
        let mut x = *s;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *s = x;
        x
    };

    for file_idx in 0..160u32 {
        let sub = dir.join(format!("pkg_{:02}", file_idx / 16));
        fs::create_dir_all(&sub).map_err(|e| format!("mkdir {}: {e}", sub.display()))?;
        let path = sub.join(format!("mod_{file_idx:03}.rs"));
        let f = File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
        let mut w = BufWriter::with_capacity(64 * 1024, f);
        let mut bytes = 0usize;
        let mut line_no = 0u32;
        while bytes < 1_024 * 1024 {
            let r = next_u64(&mut state);
            let line = if line_no % 997 == 13 {
                format!(
                    "pub fn worker_{:04}(input: &[u8], tag: u64) -> usize {{ input.len() ^ {} }}\n",
                    (r % 9000) + 100,
                    r & 0xffff
                )
            } else if line_no % 1409 == 7 {
                format!(
                    "// marker FASTC_NEEDLE_ALPHA file={file_idx} line={line_no} hash={r:016x}\n"
                )
            } else if line_no % 1777 == 29 {
                format!(
                    "// marker FASTC_NEEDLE_OMEGA file={file_idx} line={line_no} hash={r:016x}\n"
                )
            } else {
                format!(
                    "    let acc_{:02} = compute_step(state_{:02}, 0x{:016x}u64, idx_{:04}); // pad_abcdefghij_klmnopqrst_0123456789\n",
                    r & 0x1f,
                    (r >> 8) & 0x1f,
                    r,
                    line_no % 4096
                )
            };
            w.write_all(line.as_bytes()).map_err(|e| format!("write corpus: {e}"))?;
            bytes += line.len();
            line_no += 1;
        }
        w.flush().map_err(|e| format!("flush corpus: {e}"))?;
    }
    fs::write(&sentinel, b"ok\n").map_err(|e| format!("write sentinel: {e}"))?;
    Ok(dir)
}

fn ensure_fd_tree() -> Result<PathBuf, String> {
    let dir = PathBuf::from(CORPUS_ROOT_DIR).join("fd-tree");
    let sentinel = dir.join(".ready_v1");
    if sentinel.is_file() {
        return Ok(dir);
    }
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    println!("[corpus] generating deterministic 65,536-file directory tree in {} ...", dir.display());

    let exts = ["rs", "toml", "md", "log", "txt", "json", "rs", "c"];
    // 16 * 16 * 16 = 4,096 dirs * 16 files = 65,536 files
    for a in 0..16u32 {
        for b in 0..16u32 {
            for c in 0..16u32 {
                let d = dir.join(format!("d{a:02}/s{b:02}/p{c:02}"));
                fs::create_dir_all(&d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
                for k in 0..16u32 {
                    let ext = exts[((a + b + c + k) as usize) % exts.len()];
                    let fname = format!("mod_{:02}_{}.{}", (a * 16 + b) % 64, k, ext);
                    let f = d.join(fname);
                    File::create(&f).map_err(|e| format!("create {}: {e}", f.display()))?;
                }
            }
        }
    }
    fs::write(&sentinel, b"ok\n").map_err(|e| format!("write sentinel: {e}"))?;
    Ok(dir)
}

struct EditGuard {
    path: PathBuf,
    original: String,
}

impl EditGuard {
    fn new(repo: &Path, rel: &str) -> Result<Self, String> {
        let path = repo.join(rel);
        let original = fs::read_to_string(&path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        Ok(Self { path, original })
    }

    fn apply_probe(&self, needle: &str, tag: u64) -> Result<(), String> {
        let replacement = format!("{needle}\n    std::hint::black_box({tag}u64);");
        let patched = self.original.replacen(needle, &replacement, 1);
        if patched == self.original {
            return Err(format!("failed to apply probe to {}", self.path.display()));
        }
        fs::write(&self.path, patched).map_err(|e| format!("write {}: {e}", self.path.display()))?;
        Ok(())
    }

    fn restore(&self) -> Result<(), String> {
        fs::write(&self.path, &self.original)
            .map_err(|e| format!("restore {}: {e}", self.path.display()))
    }
}

impl Drop for EditGuard {
    fn drop(&mut self) {
        let _ = fs::write(&self.path, &self.original);
    }
}

#[derive(Clone, Debug)]
struct VariantConfig {
    id: String,
    label: String,
    program: PathBuf,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    is_release: bool,
    needs_fastc_cache: bool,
    notes: Option<String>,
}

fn run_build_command(
    repo: &Path,
    target_dir: &Path,
    fastc_cache_dir: Option<&Path>,
    cfg: &VariantConfig,
) -> Result<f64, String> {
    let mut cmd = Command::new(&cfg.program);
    cmd.current_dir(repo);
    cmd.args(&cfg.args);
    cmd.env("CARGO_TARGET_DIR", target_dir);
    // Clear inherited overrides so each baseline is completely isolated.
    for key in [
        "RUSTC_WRAPPER",
        "RUSTFLAGS",
        "CARGO_INCREMENTAL",
        "CARGO_PROFILE_RELEASE_LTO",
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
        "FASTC_CACHE_DIR",
        "FASTC_MODE",
        "FASTC_PRELINK_OPT",
        "FASTC_DEP_MODE",
    ] {
        cmd.env_remove(key);
    }
    if let Some(cdir) = fastc_cache_dir {
        cmd.env("FASTC_CACHE_DIR", cdir);
    }
    for (k, v) in &cfg.envs {
        cmd.env(k, v);
    }
    let start = Instant::now();
    let out = cmd
        .output()
        .map_err(|e| format!("spawn {}: {e}", cfg.program.display()))?;
    let secs = start.elapsed().as_secs_f64();
    if !out.status.success() {
        return Err(format!(
            "{} {:?} failed (exit {:?}):\n{}",
            cfg.program.display(),
            cfg.args,
            out.status.code(),
            tail_str(&String::from_utf8_lossy(&out.stderr), 35)
        ));
    }
    Ok(secs)
}

fn measure_variant(
    spec: &TargetSpec,
    repo: &Path,
    work_dir: &Path,
    cfg: &VariantConfig,
    warm_rounds: usize,
    tag_seed: &mut u64,
) -> BuildVariantResult {
    println!("\n--- [{}] Running variant: {} ({}) ---", spec.name, cfg.id, cfg.label);
    let target_dir = work_dir.join(format!("target-{}", cfg.id));
    let cache_dir = work_dir.join(format!("cache-{}", cfg.id));
    let _ = fs::remove_dir_all(&target_dir);
    let _ = fs::remove_dir_all(&cache_dir);
    let fastc_cache = if cfg.needs_fastc_cache {
        let _ = fs::create_dir_all(&cache_dir);
        Some(cache_dir.as_path())
    } else {
        None
    };

    let cmd_desc = format!(
        "{} {} [{}]",
        cfg.program.display(),
        cfg.args.join(" "),
        cfg.envs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ")
    );

    // 1. Cold build
    let cold_s = match run_build_command(repo, &target_dir, fastc_cache, cfg) {
        Ok(s) => {
            println!("  cold:         {s:.3}s");
            s
        }
        Err(e) => {
            eprintln!("  [FAIL] cold build failed: {e}");
            return BuildVariantResult {
                id: cfg.id.clone(),
                label: cfg.label.clone(),
                command_desc: cmd_desc,
                ok: false,
                error: Some(e),
                cold_s: 0.0,
                noop_s: 0.0,
                warm_private_median_s: 0.0,
                warm_private_samples_s: vec![],
                warm_generic_median_s: 0.0,
                warm_generic_samples_s: vec![],
                stripped_bytes: None,
                bin_copy_path: None,
                notes: cfg.notes.clone(),
            };
        }
    };

    // Snapshot the clean cold-built release binary for stripped size & runtime parity!
    let mut stripped_bytes = None;
    let mut bin_copy_path = None;
    if cfg.is_release {
        let built_bin = target_dir.join("release").join(spec.bin_name);
        if built_bin.is_file() {
            let copy = work_dir.join(format!("bin-{}-{}", spec.bin_name, cfg.id));
            if fs::copy(&built_bin, &copy).is_ok() {
                bin_copy_path = Some(copy.clone());
                let stripped_copy = work_dir.join(format!("bin-{}-{}.stripped", spec.bin_name, cfg.id));
                if fs::copy(&built_bin, &stripped_copy).is_ok() {
                    let _ = Command::new("strip")
                        .arg("--strip-all")
                        .arg(&stripped_copy)
                        .status();
                    if let Ok(meta) = fs::metadata(&stripped_copy) {
                        stripped_bytes = Some(meta.len());
                        println!("  stripped sz:  {} bytes ({:.2} MiB)", meta.len(), meta.len() as f64 / (1024.0 * 1024.0));
                    }
                    let _ = fs::remove_file(&stripped_copy);
                }
            }
        }
    }

    // 2. No-op build
    let noop_s = match run_build_command(repo, &target_dir, fastc_cache, cfg) {
        Ok(s) => {
            println!("  no-op:        {s:.3}s");
            s
        }
        Err(e) => {
            eprintln!("  [FAIL] no-op build failed: {e}");
            0.0
        }
    };

    // 3. Warm 1-line private edit (median of warm_rounds)
    let mut warm_private_samples_s = Vec::with_capacity(warm_rounds);
    match EditGuard::new(repo, spec.private_edit.rel_path) {
        Ok(guard) => {
            for r in 0..warm_rounds {
                *tag_seed += 1;
                if let Err(e) = guard.apply_probe(spec.private_edit.needle, *tag_seed) {
                    eprintln!("  [FAIL] private edit apply: {e}");
                    break;
                }
                match run_build_command(repo, &target_dir, fastc_cache, cfg) {
                    Ok(s) => {
                        println!("  warm priv #{}: {s:.3}s", r + 1);
                        warm_private_samples_s.push(s);
                    }
                    Err(e) => {
                        eprintln!("  [FAIL] warm private edit failed: {e}");
                        let _ = guard.restore();
                        return BuildVariantResult {
                            id: cfg.id.clone(),
                            label: cfg.label.clone(),
                            command_desc: cmd_desc,
                            ok: false,
                            error: Some(e),
                            cold_s,
                            noop_s,
                            warm_private_median_s: 0.0,
                            warm_private_samples_s,
                            warm_generic_median_s: 0.0,
                            warm_generic_samples_s: vec![],
                            stripped_bytes,
                            bin_copy_path,
                            notes: cfg.notes.clone(),
                        };
                    }
                }
            }
            let _ = guard.restore();
        }
        Err(e) => eprintln!("  [FAIL] private edit guard: {e}"),
    }

    // Rebuild clean baseline silently? Actually we can immediately do generic edit on the restored file
    // after 1 quick restore-sync build so private edit restoration doesn't mix into generic edit #1!
    let _ = run_build_command(repo, &target_dir, fastc_cache, cfg);

    // 4. Warm 1-line generic / upstream crate edit
    let mut warm_generic_samples_s = Vec::with_capacity(warm_rounds);
    match EditGuard::new(repo, spec.generic_edit.rel_path) {
        Ok(guard) => {
            for r in 0..warm_rounds {
                *tag_seed += 1;
                if let Err(e) = guard.apply_probe(spec.generic_edit.needle, *tag_seed) {
                    eprintln!("  [FAIL] generic edit apply: {e}");
                    break;
                }
                match run_build_command(repo, &target_dir, fastc_cache, cfg) {
                    Ok(s) => {
                        println!("  warm gen  #{}: {s:.3}s", r + 1);
                        warm_generic_samples_s.push(s);
                    }
                    Err(e) => {
                        eprintln!("  [FAIL] warm generic edit failed: {e}");
                        let _ = guard.restore();
                        return BuildVariantResult {
                            id: cfg.id.clone(),
                            label: cfg.label.clone(),
                            command_desc: cmd_desc,
                            ok: false,
                            error: Some(e),
                            cold_s,
                            noop_s,
                            warm_private_median_s: median(&warm_private_samples_s),
                            warm_private_samples_s,
                            warm_generic_median_s: 0.0,
                            warm_generic_samples_s,
                            stripped_bytes,
                            bin_copy_path,
                            notes: cfg.notes.clone(),
                        };
                    }
                }
            }
            let _ = guard.restore();
        }
        Err(e) => eprintln!("  [FAIL] generic edit guard: {e}"),
    }

    // Clean up large target dir to save disk space once binary copy is preserved.
    let _ = fs::remove_dir_all(&target_dir);
    let _ = fs::remove_dir_all(&cache_dir);

    BuildVariantResult {
        id: cfg.id.clone(),
        label: cfg.label.clone(),
        command_desc: cmd_desc,
        ok: true,
        error: None,
        cold_s,
        noop_s,
        warm_private_median_s: median(&warm_private_samples_s),
        warm_private_samples_s,
        warm_generic_median_s: median(&warm_generic_samples_s),
        warm_generic_samples_s,
        stripped_bytes,
        bin_copy_path,
        notes: cfg.notes.clone(),
    }
}

fn measure_runtime_rg_interleaved(
    bins: &[(String, PathBuf)],
    corpus: &Path,
    runs: usize,
) -> Result<Vec<RuntimeWorkloadResult>, String> {
    let workloads: Vec<(&str, Vec<String>)> = vec![
        (
            "rg_regex_1t",
            vec![
                "--no-ignore".into(),
                "--hidden".into(),
                "-j1".into(),
                "-c".into(),
                r"fn\s+worker_[0-9]{2,4}\(".into(),
                corpus.display().to_string(),
            ],
        ),
        (
            "rg_regex_mt",
            vec![
                "--no-ignore".into(),
                "--hidden".into(),
                "-c".into(),
                r"fn\s+worker_[0-9]{2,4}\(".into(),
                corpus.display().to_string(),
            ],
        ),
        (
            "rg_literal_1t",
            vec![
                "--no-ignore".into(),
                "--hidden".into(),
                "-j1".into(),
                "-c".into(),
                "FASTC_NEEDLE_ALPHA|FASTC_NEEDLE_OMEGA".into(),
                corpus.display().to_string(),
            ],
        ),
    ];

    let mut out = Vec::new();
    for (wname, args) in workloads {
        // 1 warmup run per binary
        for (_, bin) in bins {
            let _ = run_rg_once(bin, &args)?;
        }
        let mut samples_by_idx: Vec<Vec<f64>> = vec![Vec::with_capacity(runs); bins.len()];
        let mut counts_by_idx: Vec<u64> = vec![0; bins.len()];
        // Interleave variants per round to cancel transient host-load drift.
        for _ in 0..runs {
            for (idx, (_, bin)) in bins.iter().enumerate() {
                let (ms, count) = run_rg_once(bin, &args)?;
                samples_by_idx[idx].push(ms);
                counts_by_idx[idx] = count;
            }
        }
        for (idx, (variant_id, _)) in bins.iter().enumerate() {
            let samples = &samples_by_idx[idx];
            let med = median(samples);
            let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
            let max = samples.iter().copied().fold(0.0_f64, f64::max);
            println!(
                "  runtime {:14} {:24}: median={:7.2}ms (min={:6.2}, max={:6.2}, matches={})",
                wname, variant_id, med, min, max, counts_by_idx[idx]
            );
            out.push(RuntimeWorkloadResult {
                workload: wname.into(),
                variant_id: variant_id.clone(),
                median_ms: med,
                min_ms: min,
                max_ms: max,
                samples_ms: samples.clone(),
                match_count: counts_by_idx[idx],
                delta_pct_vs_stock_thinlto: None,
                parity_ok: true,
            });
        }
    }
    Ok(out)
}

fn run_rg_once(bin: &Path, args: &[String]) -> Result<(f64, u64), String> {
    let start = Instant::now();
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("run {}: {e}", bin.display()))?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    if !out.status.success() {
        return Err(format!(
            "rg failed (code {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut sum = 0u64;
    for line in stdout.lines() {
        if let Some((_, num)) = line.rsplit_once(':') {
            if let Ok(n) = num.trim().parse::<u64>() {
                sum += n;
            }
        }
    }
    Ok((ms, sum))
}

fn measure_runtime_fd_interleaved(
    bins: &[(String, PathBuf)],
    tree: &Path,
    runs: usize,
) -> Result<Vec<RuntimeWorkloadResult>, String> {
    let workloads: Vec<(&str, Vec<String>)> = vec![
        (
            "fd_walk_1t",
            vec![
                "--no-ignore".into(),
                "--hidden".into(),
                "-j1".into(),
                "-e".into(),
                "rs".into(),
                "mod_[0-9]+_7".into(),
                tree.display().to_string(),
            ],
        ),
        (
            "fd_walk_mt",
            vec![
                "--no-ignore".into(),
                "--hidden".into(),
                "-e".into(),
                "rs".into(),
                "mod_[0-9]+_7".into(),
                tree.display().to_string(),
            ],
        ),
    ];

    let mut out = Vec::new();
    for (wname, args) in workloads {
        for (_, bin) in bins {
            let _ = run_fd_once(bin, &args)?;
        }
        let mut samples_by_idx: Vec<Vec<f64>> = vec![Vec::with_capacity(runs); bins.len()];
        let mut counts_by_idx: Vec<u64> = vec![0; bins.len()];
        for _ in 0..runs {
            for (idx, (_, bin)) in bins.iter().enumerate() {
                let (ms, n) = run_fd_once(bin, &args)?;
                samples_by_idx[idx].push(ms);
                counts_by_idx[idx] = n;
            }
        }
        for (idx, (variant_id, _)) in bins.iter().enumerate() {
            let samples = &samples_by_idx[idx];
            let med = median(samples);
            let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
            let max = samples.iter().copied().fold(0.0_f64, f64::max);
            println!(
                "  runtime {:14} {:24}: median={:7.2}ms (min={:6.2}, max={:6.2}, entries={})",
                wname, variant_id, med, min, max, counts_by_idx[idx]
            );
            out.push(RuntimeWorkloadResult {
                workload: wname.into(),
                variant_id: variant_id.clone(),
                median_ms: med,
                min_ms: min,
                max_ms: max,
                samples_ms: samples.clone(),
                match_count: counts_by_idx[idx],
                delta_pct_vs_stock_thinlto: None,
                parity_ok: true,
            });
        }
    }
    Ok(out)
}

fn run_fd_once(bin: &Path, args: &[String]) -> Result<(f64, u64), String> {
    let start = Instant::now();
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("run {}: {e}", bin.display()))?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    if !out.status.success() {
        return Err(format!(
            "fd failed (code {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let lines = out.stdout.iter().filter(|&&b| b == b'\n').count() as u64;
    Ok((ms, lines))
}

fn run_test_suite(
    spec: &TargetSpec,
    repo: &Path,
    work_dir: &Path,
    variant_id: &str,
    program: &Path,
    extra_envs: &[(&str, &str)],
    check_zero_thinlto: bool,
) -> TestSafetyResult {
    println!("\n--- [{}] Running test suite: {} ---", spec.name, variant_id);
    let target_dir = work_dir.join(format!("test-target-{variant_id}"));
    let cache_dir = work_dir.join(format!("test-cache-{variant_id}"));
    let _ = fs::remove_dir_all(&target_dir);
    let _ = fs::remove_dir_all(&cache_dir);
    if check_zero_thinlto {
        let _ = fs::create_dir_all(&cache_dir);
    }

    let mut cmd = Command::new(program);
    cmd.current_dir(repo);
    cmd.args(["test", "--release", "--locked", "--offline"]);
    cmd.args(spec.test_args);
    cmd.env("CARGO_TARGET_DIR", &target_dir);
    for key in [
        "RUSTC_WRAPPER",
        "RUSTFLAGS",
        "CARGO_INCREMENTAL",
        "CARGO_PROFILE_RELEASE_LTO",
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
        "FASTC_CACHE_DIR",
        "FASTC_MODE",
        "FASTC_PRELINK_OPT",
    ] {
        cmd.env_remove(key);
    }
    if check_zero_thinlto {
        cmd.env("FASTC_CACHE_DIR", &cache_dir);
    }
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }

    let start = Instant::now();
    let res = cmd.output();
    let duration_s = start.elapsed().as_secs_f64();

    let thinlto_entries = if check_zero_thinlto {
        Some(count_files_recursive(&cache_dir.join("thinlto")))
    } else {
        None
    };

    let _ = fs::remove_dir_all(&target_dir);
    let _ = fs::remove_dir_all(&cache_dir);

    match res {
        Ok(out) => {
            let passed = out.status.success();
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            println!(
                "  test {}: passed={} duration={:.2}s thinlto_entries={:?}",
                variant_id, passed, duration_s, thinlto_entries
            );
            TestSafetyResult {
                variant_id: variant_id.into(),
                passed,
                duration_s,
                thinlto_entries_created: thinlto_entries,
                output_tail: tail_str(&combined, 12),
            }
        }
        Err(e) => TestSafetyResult {
            variant_id: variant_id.into(),
            passed: false,
            duration_s,
            thinlto_entries_created: thinlto_entries,
            output_tail: format!("spawn error: {e}"),
        },
    }
}

fn count_files_recursive(dir: &Path) -> usize {
    if !dir.exists() {
        return 0;
    }
    let mut count = 0usize;
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                count += count_files_recursive(&p);
            } else if p.is_file() {
                count += 1;
            }
        }
    }
    count
}

fn run_tmpfs_probe(
    spec: &TargetSpec,
    repo: &Path,
    warm_rounds: usize,
    tag_seed: &mut u64,
) -> TmpfsProbeResult {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        return TmpfsProbeResult {
            available: false,
            disk_warm_dev_median_s: None,
            tmpfs_warm_dev_median_s: None,
            delta_ms: None,
        };
    }
    let tmpfs_target = shm.join(format!("fastc-gates-tmpfs-{}", spec.name));
    let _ = fs::remove_dir_all(&tmpfs_target);
    if fs::create_dir_all(&tmpfs_target).is_err() {
        return TmpfsProbeResult {
            available: false,
            disk_warm_dev_median_s: None,
            tmpfs_warm_dev_median_s: None,
            delta_ms: None,
        };
    }

    let cfg = VariantConfig {
        id: "tmpfs_dev".into(),
        label: "CARGO_INCREMENTAL=1 dev on tmpfs".into(),
        program: PathBuf::from("cargo"),
        args: vec!["build".into(), "--locked".into(), "--offline".into()],
        envs: vec![("CARGO_INCREMENTAL".into(), "1".into())],
        is_release: false,
        needs_fastc_cache: false,
        notes: None,
    };

    println!("\n--- [{}] Gate 0.2 tmpfs dev staging probe (/dev/shm) ---", spec.name);
    let _ = run_build_command(repo, &tmpfs_target, None, &cfg);
    let mut samples = Vec::new();
    if let Ok(guard) = EditGuard::new(repo, spec.private_edit.rel_path) {
        for _ in 0..warm_rounds {
            *tag_seed += 1;
            if guard.apply_probe(spec.private_edit.needle, *tag_seed).is_ok() {
                if let Ok(s) = run_build_command(repo, &tmpfs_target, None, &cfg) {
                    samples.push(s);
                }
            }
        }
        let _ = guard.restore();
    }
    let _ = fs::remove_dir_all(&tmpfs_target);
    let tmpfs_med = if samples.is_empty() {
        None
    } else {
        let m = median(&samples);
        println!("  tmpfs warm dev median: {m:.3}s");
        Some(m)
    };
    TmpfsProbeResult {
        available: true,
        disk_warm_dev_median_s: None,
        tmpfs_warm_dev_median_s: tmpfs_med,
        delta_ms: None,
    }
}

fn run_target(spec: &TargetSpec, cli: &Cli, host: &HostInfo) -> Result<TargetReport, String> {
    println!("\n============================================================");
    println!("TARGET: {}", spec.name);
    println!("============================================================");

    let (repo, commit, origin) = prepare_repo(spec)?;
    let work_dir = PathBuf::from(WORK_ROOT_DIR).join(spec.name);
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("mkdir {}: {e}", work_dir.display()))?;

    let mut tag_seed: u64 = 1000;
    let mut variants: Vec<BuildVariantResult> = Vec::new();

    // Helper for fd where Cargo.toml forces lto=true, cgu=1
    let non_lto_envs = |incr: &str| -> Vec<(String, String)> {
        let mut e = vec![("CARGO_INCREMENTAL".into(), incr.into())];
        if spec.overrides_release_lto_fat {
            e.push(("CARGO_PROFILE_RELEASE_LTO".into(), "false".into()));
            e.push(("CARGO_PROFILE_RELEASE_CODEGEN_UNITS".into(), "16".into()));
        }
        e
    };
    let thinlto_envs = |incr: &str| -> Vec<(String, String)> {
        let mut e = vec![
            ("CARGO_INCREMENTAL".into(), incr.into()),
            ("CARGO_PROFILE_RELEASE_LTO".into(), "thin".into()),
        ];
        if spec.overrides_release_lto_fat {
            e.push(("CARGO_PROFILE_RELEASE_CODEGEN_UNITS".into(), "16".into()));
        }
        e
    };

    // Baseline 1a: Cargo Release default (INCR=0, non-LTO)
    let b1_default = VariantConfig {
        id: "cargo_release_default".into(),
        label: "Cargo Release (INCR=0, default non-LTO)".into(),
        program: PathBuf::from("cargo"),
        args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
        envs: non_lto_envs("0"),
        is_release: true,
        needs_fastc_cache: false,
        notes: if spec.overrides_release_lto_fat {
            Some("fd Cargo.toml sets lto=true,cgu=1; normalized to LTO=false,cgu=16 for non-LTO release baseline".into())
        } else {
            None
        },
    };
    let res_b1_default = measure_variant(spec, &repo, &work_dir, &b1_default, cli.warm_rounds, &mut tag_seed);
    variants.push(res_b1_default.clone());

    // Baseline 1b: Cargo Release ThinLTO (INCR=0, lto=thin)
    let b1_thin = VariantConfig {
        id: "cargo_release_thinlto".into(),
        label: "Cargo Release (INCR=0, lto=thin)".into(),
        program: PathBuf::from("cargo"),
        args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
        envs: thinlto_envs("0"),
        is_release: true,
        needs_fastc_cache: false,
        notes: None,
    };
    let res_b1_thin = measure_variant(spec, &repo, &work_dir, &b1_thin, cli.warm_rounds, &mut tag_seed);
    variants.push(res_b1_thin.clone());

    // Baseline 2a: Cargo Incremental dev (CARGO_INCREMENTAL=1)
    let b2_dev = VariantConfig {
        id: "cargo_incr_dev".into(),
        label: "Cargo Incremental (INCR=1, dev)".into(),
        program: PathBuf::from("cargo"),
        args: vec!["build".into(), "--locked".into(), "--offline".into()],
        envs: vec![("CARGO_INCREMENTAL".into(), "1".into())],
        is_release: false,
        needs_fastc_cache: false,
        notes: None,
    };
    let res_b2_dev = measure_variant(spec, &repo, &work_dir, &b2_dev, cli.warm_rounds, &mut tag_seed);
    variants.push(res_b2_dev.clone());

    // Baseline 2b: Cargo Incremental plain release (CARGO_INCREMENTAL=1, non-LTO)
    let b2_rel = VariantConfig {
        id: "cargo_incr_release".into(),
        label: "Cargo Incremental (INCR=1, plain release)".into(),
        program: PathBuf::from("cargo"),
        args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
        envs: non_lto_envs("1"),
        is_release: true,
        needs_fastc_cache: false,
        notes: None,
    };
    let res_b2_rel = measure_variant(spec, &repo, &work_dir, &b2_rel, cli.warm_rounds, &mut tag_seed);
    variants.push(res_b2_rel);

    // Baseline 2c: Cargo Incremental release ThinLTO (CARGO_INCREMENTAL=1, lto=thin)
    let b2_thin = VariantConfig {
        id: "cargo_incr_thinlto".into(),
        label: "Cargo Incremental (INCR=1, lto=thin)".into(),
        program: PathBuf::from("cargo"),
        args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
        envs: thinlto_envs("1"),
        is_release: true,
        needs_fastc_cache: false,
        notes: None,
    };
    let res_b2_thin = measure_variant(spec, &repo, &work_dir, &b2_thin, cli.warm_rounds, &mut tag_seed);
    variants.push(res_b2_thin.clone());

    // Baseline 3: Corgi / sccache crate-CAS baseline
    if let Some(sccache) = &host.sccache_path {
        let b3_sccache = VariantConfig {
            id: "sccache_release_thinlto".into(),
            label: "sccache crate-CAS (INCR=0, lto=thin)".into(),
            program: PathBuf::from("cargo"),
            args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
            envs: {
                let mut e = thinlto_envs("0");
                e.push(("RUSTC_WRAPPER".into(), sccache.clone()));
                e
            },
            is_release: true,
            needs_fastc_cache: false,
            notes: Some("Real sccache installed in PATH".into()),
        };
        variants.push(measure_variant(spec, &repo, &work_dir, &b3_sccache, cli.warm_rounds, &mut tag_seed));
    } else {
        // Exact INCR=0 edited-crate miss time (all unedited deps already cached in target/,
        // edited crate misses crate-level CAS and compiles cleanly with CARGO_INCREMENTAL=0).
        variants.push(BuildVariantResult {
            id: "crate_cas_miss_default".into(),
            label: "Crate-CAS miss (INCR=0 non-LTO; corgi/sccache not installed)".into(),
            command_desc: "Derived directly from cargo_release_default INCR=0 warm edited-crate miss".into(),
            ok: res_b1_default.ok,
            error: res_b1_default.error.clone(),
            cold_s: res_b1_default.cold_s,
            noop_s: res_b1_default.noop_s,
            warm_private_median_s: res_b1_default.warm_private_median_s,
            warm_private_samples_s: res_b1_default.warm_private_samples_s.clone(),
            warm_generic_median_s: res_b1_default.warm_generic_median_s,
            warm_generic_samples_s: res_b1_default.warm_generic_samples_s.clone(),
            stripped_bytes: res_b1_default.stripped_bytes,
            bin_copy_path: None,
            notes: Some("corgi and sccache are not installed on this host; exact INCR=0 edited-crate miss time equals cargo_release_default warm edit time (unchanged deps hit, edited crate misses whole-crate CAS; note Corgi also defaults to INCR=0 in --release and does not support LTO)".into()),
        });
        variants.push(BuildVariantResult {
            id: "crate_cas_miss_thinlto".into(),
            label: "Crate-CAS miss (INCR=0 lto=thin; corgi/sccache not installed)".into(),
            command_desc: "Derived directly from cargo_release_thinlto INCR=0 warm edited-crate miss".into(),
            ok: res_b1_thin.ok,
            error: res_b1_thin.error.clone(),
            cold_s: res_b1_thin.cold_s,
            noop_s: res_b1_thin.noop_s,
            warm_private_median_s: res_b1_thin.warm_private_median_s,
            warm_private_samples_s: res_b1_thin.warm_private_samples_s.clone(),
            warm_generic_median_s: res_b1_thin.warm_generic_median_s,
            warm_generic_samples_s: res_b1_thin.warm_generic_samples_s.clone(),
            stripped_bytes: res_b1_thin.stripped_bytes,
            bin_copy_path: None,
            notes: Some("corgi and sccache are not installed on this host; exact INCR=0 edited-crate miss time equals cargo_release_thinlto warm edit time".into()),
        });
    }

    // Gate 0.2 tmpfs probe
    let mut tmpfs_probe = run_tmpfs_probe(spec, &repo, cli.warm_rounds, &mut tag_seed);
    if tmpfs_probe.available {
        tmpfs_probe.disk_warm_dev_median_s = Some(res_b2_dev.warm_private_median_s);
        if let Some(t) = tmpfs_probe.tmpfs_warm_dev_median_s {
            tmpfs_probe.delta_ms = Some((res_b2_dev.warm_private_median_s - t) * 1000.0);
        }
    }

    // fastc variants (Mode B default `auto` O1, Gate 0.2 Mode A `native-cgu`)
    let mut ran_fastc = false;
    if host.fastc_available {
        ran_fastc = true;
        let fastc_auto_envs = {
            let mut e = vec![
                ("FASTC_MODE".into(), "auto".into()),
                ("FASTC_PRELINK_OPT".into(), "O1".into()),
            ];
            if spec.overrides_release_lto_fat {
                e.push(("CARGO_PROFILE_RELEASE_LTO".into(), "thin".into()));
            }
            e
        };
        let cfg_auto = VariantConfig {
            id: "fastc_auto_o1".into(),
            label: "fastc Mode B (auto: native -O3 deps + ThinLTO ws, O1)".into(),
            program: cli.fastc_bin.clone(),
            args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
            envs: fastc_auto_envs,
            is_release: true,
            needs_fastc_cache: true,
            notes: if spec.overrides_release_lto_fat {
                Some("CARGO_PROFILE_RELEASE_LTO=thin set so fd's lto=fat does not trigger fail-open passthrough".into())
            } else {
                None
            },
        };
        let res_auto = measure_variant(spec, &repo, &work_dir, &cfg_auto, cli.warm_rounds, &mut tag_seed);
        variants.push(res_auto);

        if !cli.skip_mode_a {
            let mut mode_a_envs = vec![("FASTC_MODE".into(), "native-cgu".into())];
            if spec.overrides_release_lto_fat {
                mode_a_envs.push(("CARGO_PROFILE_RELEASE_LTO".into(), "false".into()));
            }
            let cfg_mode_a = VariantConfig {
                id: "fastc_mode_a_native_cgu".into(),
                label: "fastc Mode A (native-cgu rust-lld -r CAS)".into(),
                program: cli.fastc_bin.clone(),
                args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
                envs: mode_a_envs,
                is_release: true,
                needs_fastc_cache: true,
                notes: None,
            };
            let res_a = measure_variant(spec, &repo, &work_dir, &cfg_mode_a, cli.warm_rounds, &mut tag_seed);
            variants.push(res_a);
        }
    }

    // Runtime Speed Parity benchmarks (interleaved rounds across variants to cancel host load drift)
    let mut runtime = Vec::new();
    let mut o1_regressed_gt_2pct = false;
    let measure_bins_runtime = |bins: &[(String, PathBuf)]| -> Result<Vec<RuntimeWorkloadResult>, String> {
        match spec.name {
            "ripgrep" => {
                let corpus = ensure_rg_corpus()?;
                measure_runtime_rg_interleaved(bins, &corpus, cli.runtime_runs)
            }
            "fd" => {
                let tree = ensure_fd_tree()?;
                measure_runtime_fd_interleaved(bins, &tree, cli.runtime_runs)
            }
            _ => Ok(vec![]),
        }
    };

    if spec.name == "ripgrep" || spec.name == "fd" {
        println!("\n--- [{}] Runtime Speed Parity (interleaved {}-run median) ---", spec.name, cli.runtime_runs);
        let rt_ids = [
            "cargo_release_default",
            "cargo_release_thinlto",
            "fastc_auto_o1",
            "fastc_mode_a_native_cgu",
        ];
        let mut bins_to_bench = Vec::new();
        for id in rt_ids {
            if let Some(v) = variants.iter().find(|v| v.id == id && v.ok) {
                if let Some(bin) = &v.bin_copy_path {
                    bins_to_bench.push((id.to_string(), bin.clone()));
                }
            }
        }
        if !bins_to_bench.is_empty() {
            match measure_bins_runtime(&bins_to_bench) {
                Ok(mut rows) => runtime.append(&mut rows),
                Err(e) => eprintln!("  [warn] runtime bench failed: {e}"),
            }
        }
        compute_runtime_deltas(&mut runtime);

        // Check if default fastc_auto_o1 regressed > 2.0% on any workload -> run O2 fallback!
        for r in &runtime {
            if r.variant_id == "fastc_auto_o1" {
                if let Some(d) = r.delta_pct_vs_stock_thinlto {
                    if d > 2.0 {
                        o1_regressed_gt_2pct = true;
                    }
                }
            }
        }
        if ran_fastc && (o1_regressed_gt_2pct || cli.include_o2) {
            println!(
                "\n--- [{}] Running FASTC_PRELINK_OPT=O2 ({}) ---",
                spec.name,
                if o1_regressed_gt_2pct {
                    "triggered by O1 >2% runtime delta"
                } else {
                    "requested via --include-o2"
                }
            );
            let mut fastc_o2_envs = vec![
                ("FASTC_MODE".into(), "auto".into()),
                ("FASTC_PRELINK_OPT".into(), "O2".into()),
            ];
            if spec.overrides_release_lto_fat {
                fastc_o2_envs.push(("CARGO_PROFILE_RELEASE_LTO".into(), "thin".into()));
            }
            let cfg_o2 = VariantConfig {
                id: "fastc_auto_o2".into(),
                label: "fastc Mode B (auto, prelink=O2)".into(),
                program: cli.fastc_bin.clone(),
                args: vec!["build".into(), "--release".into(), "--locked".into(), "--offline".into()],
                envs: fastc_o2_envs,
                is_release: true,
                needs_fastc_cache: true,
                notes: Some(if o1_regressed_gt_2pct {
                    "Fallback triggered because O1 exceeded 2% runtime threshold".into()
                } else {
                    "Explicit O2 comparison".into()
                }),
            };
            let res_o2 = measure_variant(spec, &repo, &work_dir, &cfg_o2, cli.warm_rounds, &mut tag_seed);
            if res_o2.ok {
                if let Some(bin_o2) = &res_o2.bin_copy_path {
                    // Interleave O2 directly against stock ThinLTO for clean delta.
                    let mut pair = Vec::new();
                    if let Some(st) = variants.iter().find(|v| v.id == "cargo_release_thinlto" && v.ok) {
                        if let Some(sb) = &st.bin_copy_path {
                            pair.push(("cargo_release_thinlto_o2ref".to_string(), sb.clone()));
                        }
                    }
                    pair.push(("fastc_auto_o2".to_string(), bin_o2.clone()));
                    if let Ok(rows) = measure_bins_runtime(&pair) {
                        for r in rows {
                            if r.variant_id == "fastc_auto_o2" {
                                runtime.push(r);
                            }
                        }
                        compute_runtime_deltas(&mut runtime);
                    }
                }
            }
            variants.push(res_o2);
        }
    }

    // Full cargo test --release pass + Gate 0.2 zero ThinLTO entries check
    let mut tests = Vec::new();
    if !cli.skip_tests {
        let mut stock_test_envs: Vec<(&str, &str)> = vec![("CARGO_INCREMENTAL", "0")];
        if spec.overrides_release_lto_fat {
            stock_test_envs.push(("CARGO_PROFILE_RELEASE_LTO", "thin"));
            stock_test_envs.push(("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16"));
        }
        tests.push(run_test_suite(
            spec,
            &repo,
            &work_dir,
            "stock_cargo_test_release",
            Path::new("cargo"),
            &stock_test_envs,
            false,
        ));
        if ran_fastc {
            let mut fastc_test_envs: Vec<(&str, &str)> = vec![("FASTC_MODE", "auto")];
            if spec.overrides_release_lto_fat {
                fastc_test_envs.push(("CARGO_PROFILE_RELEASE_LTO", "thin"));
            }
            tests.push(run_test_suite(
                spec,
                &repo,
                &work_dir,
                "fastc_test_release",
                &cli.fastc_bin,
                &fastc_test_envs,
                true,
            ));
        }
    }

    // Clean up copied binaries now that runtime checks are complete
    for v in &variants {
        if let Some(p) = &v.bin_copy_path {
            let _ = fs::remove_file(p);
        }
    }

    // Evaluate Gate 0.1 and Gate 0.2 verdicts
    let (gate_0_1_pass, gate_0_1_active_prelink, gate_0_1_reasons, gate_0_2_pass, gate_0_2_reasons) =
        evaluate_gates(ran_fastc, &variants, &runtime, &tests, cli.skip_tests, cli.skip_mode_a);

    Ok(TargetReport {
        target: spec.name.into(),
        commit,
        source_origin: origin,
        private_edit_label: spec.private_edit.label.into(),
        generic_edit_label: spec.generic_edit.label.into(),
        variants,
        runtime,
        tests,
        tmpfs_probe: Some(tmpfs_probe),
        gate_0_1_pass,
        gate_0_1_active_prelink,
        gate_0_1_reasons,
        gate_0_2_pass,
        gate_0_2_reasons,
    })
}

fn compute_runtime_deltas(runtime: &mut [RuntimeWorkloadResult]) {
    let mut ref_meds: BTreeMap<String, (f64, u64)> = BTreeMap::new();
    for r in runtime.iter() {
        if r.variant_id == "cargo_release_thinlto" {
            ref_meds.insert(r.workload.clone(), (r.median_ms, r.match_count));
        }
    }
    for r in runtime.iter_mut() {
        if let Some(&(ref_ms, ref_count)) = ref_meds.get(&r.workload) {
            if ref_ms > 0.0 {
                r.delta_pct_vs_stock_thinlto = Some(((r.median_ms - ref_ms) / ref_ms) * 100.0);
            }
            r.parity_ok = r.match_count == ref_count;
        }
    }
}

fn evaluate_gates(
    ran_fastc: bool,
    variants: &[BuildVariantResult],
    runtime: &[RuntimeWorkloadResult],
    tests: &[TestSafetyResult],
    skip_tests: bool,
    skip_mode_a: bool,
) -> (Option<bool>, Option<String>, Vec<String>, Option<bool>, Vec<String>) {
    if !ran_fastc {
        return (
            None,
            None,
            vec!["fastc not yet run (--baselines-only or fastc binary missing)".into()],
            None,
            vec!["fastc not yet run".into()],
        );
    }

    let stock_thin = variants.iter().find(|v| v.id == "cargo_release_thinlto" && v.ok);
    let incr_thin = variants.iter().find(|v| v.id == "cargo_incr_thinlto" && v.ok);
    let fastc_o2 = variants.iter().find(|v| v.id == "fastc_auto_o2" && v.ok);

    // Choose active Mode B candidate: O1 if it passes <=2% runtime parity, else O2 if available.
    let check_candidate = |cand_id: &str| -> (bool, Vec<String>) {
        let mut reasons = Vec::new();
        let mut pass = true;
        let cand = match variants.iter().find(|v| v.id == cand_id && v.ok) {
            Some(v) => v,
            None => return (false, vec![format!("{cand_id} failed to build")]),
        };

        // 1. Runtime parity <= +2.0% and exact match count parity
        let cand_rt: Vec<&RuntimeWorkloadResult> =
            runtime.iter().filter(|r| r.variant_id == cand_id).collect();
        for r in &cand_rt {
            if !r.parity_ok {
                pass = false;
                reasons.push(format!("FAIL output parity on {} ({})", r.workload, cand_id));
            }
            if let Some(d) = r.delta_pct_vs_stock_thinlto {
                if d > 2.0 {
                    pass = false;
                    reasons.push(format!(
                        "FAIL runtime {} delta {:+.2}% > +2.0% ({})",
                        r.workload, d, cand_id
                    ));
                } else {
                    reasons.push(format!(
                        "PASS runtime {} delta {:+.2}% <= +2.0% ({})",
                        r.workload, d, cand_id
                    ));
                }
            }
        }

        // 2. Stripped binary size <= +5.0% vs stock_thinlto
        if let (Some(st), Some(c_sz)) = (stock_thin.and_then(|s| s.stripped_bytes), cand.stripped_bytes) {
            let sz_delta = ((c_sz as f64 - st as f64) / st as f64) * 100.0;
            if sz_delta > 5.0 {
                pass = false;
                reasons.push(format!("FAIL stripped size {:+.2}% > +5.0%", sz_delta));
            } else {
                reasons.push(format!("PASS stripped size {:+.2}% <= +5.0%", sz_delta));
            }
        }

        // 3. Warm edit speedup vs stock ThinLTO & INCR=1 ThinLTO
        if let Some(st) = stock_thin {
            let priv_x = st.warm_private_median_s / cand.warm_private_median_s.max(1e-6);
            let gen_x = st.warm_generic_median_s / cand.warm_generic_median_s.max(1e-6);
            reasons.push(format!(
                "Speedup vs Cargo Release ThinLTO: private={:.2}x, generic/upstream={:.2}x",
                priv_x, gen_x
            ));
            if priv_x <= 1.0 {
                pass = false;
                reasons.push("FAIL warm private edit not faster than stock ThinLTO".into());
            }
        }
        if let Some(it) = incr_thin {
            let priv_x = it.warm_private_median_s / cand.warm_private_median_s.max(1e-6);
            let gen_x = it.warm_generic_median_s / cand.warm_generic_median_s.max(1e-6);
            reasons.push(format!(
                "Speedup vs INCR=1 ThinLTO: private={:.2}x, generic/upstream={:.2}x",
                priv_x, gen_x
            ));
        }

        // 4. Full cargo test --release pass
        if !skip_tests {
            if let Some(t) = tests.iter().find(|t| t.variant_id == "fastc_test_release") {
                if !t.passed {
                    pass = false;
                    reasons.push("FAIL fastc test --release did not pass".into());
                } else {
                    reasons.push(format!("PASS fastc test --release ({:.2}s)", t.duration_s));
                }
            }
        }
        (pass, reasons)
    };

    let (auto_pass, auto_reasons) = check_candidate("fastc_auto_o1");
    let (g01_pass, active_prelink, g01_reasons) = if auto_pass {
        (Some(true), Some("auto/O1".into()), auto_reasons)
    } else if fastc_o2.is_some() {
        let (o2_pass, mut o2_reasons) = check_candidate("fastc_auto_o2");
        o2_reasons.insert(0, "Fallback to FASTC_PRELINK_OPT=O2 evaluated".into());
        (Some(o2_pass), Some("auto/O2".into()), o2_reasons)
    } else {
        (Some(false), Some("auto/O1".into()), auto_reasons)
    };

    // Gate 0.2: Mode A builds & parity + 0 ThinLTO entries on cargo test
    let mut g02_pass = true;
    let mut g02_reasons = Vec::new();
    if !skip_mode_a {
        match variants.iter().find(|v| v.id == "fastc_mode_a_native_cgu") {
            Some(va) if va.ok => {
                let rt_ok = runtime
                    .iter()
                    .filter(|r| r.variant_id == "fastc_mode_a_native_cgu")
                    .all(|r| r.parity_ok);
                if rt_ok {
                    g02_reasons.push(format!(
                        "PASS Mode A native-cgu build + parity (cold={:.2}s, priv={:.2}s, gen={:.2}s)",
                        va.cold_s, va.warm_private_median_s, va.warm_generic_median_s
                    ));
                } else {
                    g02_pass = false;
                    g02_reasons.push("FAIL Mode A native-cgu output parity mismatch".into());
                }
            }
            _ => {
                g02_pass = false;
                g02_reasons.push("FAIL Mode A native-cgu build failed".into());
            }
        }
    }
    if !skip_tests {
        match tests.iter().find(|t| t.variant_id == "fastc_test_release") {
            Some(t) if t.passed && t.thinlto_entries_created == Some(0) => {
                g02_reasons.push("PASS fastc test --release created 0 ThinLTO cache entries".into());
            }
            Some(t) => {
                g02_pass = false;
                g02_reasons.push(format!(
                    "FAIL fastc test --release safety: passed={}, thinlto_entries={:?}",
                    t.passed, t.thinlto_entries_created
                ));
            }
            None => {
                g02_pass = false;
                g02_reasons.push("FAIL fastc test --release was not run".into());
            }
        }
    }

    (g01_pass, active_prelink, g01_reasons, Some(g02_pass), g02_reasons)
}

fn median(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    }
}

fn tail_str(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= max_lines {
        s.trim().to_string()
    } else {
        lines[lines.len() - max_lines..].join("\n")
    }
}

fn print_markdown_summary(host: &HostInfo, reports: &[TargetReport]) {
    println!("\n============================================================");
    println!("MILESTONE 0 — REAL-WORLD 4-WAY MATRIX & GATE VERDICT");
    println!("============================================================\n");
    println!(
        "**Host**: {} CPUs | `{}` | `fastc_available={}`\n",
        host.cpus,
        host.rustc_vv.lines().next().unwrap_or("rustc"),
        host.fastc_available
    );

    for rep in reports {
        println!("### Target: `{}` (`{}`)\n", rep.target, &rep.commit[..rep.commit.len().min(12)]);
        println!(
            "- Private edit: `{}`\n- Generic / upstream edit: `{}`\n",
            rep.private_edit_label, rep.generic_edit_label
        );
        println!("| Baseline / Engine | Cold (s) | No-op (s) | Warm Private (s) | Warm Generic/Upstream (s) | Stripped Size (MiB) | Status |");
        println!("|---|---:|---:|---:|---:|---:|---|");
        for v in &rep.variants {
            let sz = v
                .stripped_bytes
                .map(|b| format!("{:.2}", b as f64 / (1024.0 * 1024.0)))
                .unwrap_or_else(|| "—".into());
            let status = if v.ok { "OK" } else { "FAIL" };
            println!(
                "| {} | {:.2} | {:.2} | {:.2} | {:.2} | {} | {} |",
                v.label,
                v.cold_s,
                v.noop_s,
                v.warm_private_median_s,
                v.warm_generic_median_s,
                sz,
                status
            );
        }

        if !rep.runtime.is_empty() {
            println!("\n#### Runtime Speed Parity (`{}`)\n", rep.target);
            println!("| Workload | Variant | Median (ms) | Min–Max (ms) | Δ vs Stock ThinLTO | Count | Parity |");
            println!("|---|---|---:|---:|---:|---:|---|");
            for r in &rep.runtime {
                let delta = r
                    .delta_pct_vs_stock_thinlto
                    .map(|d| format!("{:+.2}%", d))
                    .unwrap_or_else(|| "—".into());
                println!(
                    "| `{}` | `{}` | {:.2} | {:.2}–{:.2} | {} | {} | {} |",
                    r.workload,
                    r.variant_id,
                    r.median_ms,
                    r.min_ms,
                    r.max_ms,
                    delta,
                    r.match_count,
                    if r.parity_ok { "PASS" } else { "FAIL" }
                );
            }
        }

        if !rep.tests.is_empty() {
            println!("\n#### Test Suite & Gate 0.2 Safety (`{}`)\n", rep.target);
            for t in &rep.tests {
                println!(
                    "- `{}`: passed=`{}` ({:.2}s), thinlto_entries=`{:?}`",
                    t.variant_id, t.passed, t.duration_s, t.thinlto_entries_created
                );
            }
        }

        if let Some(tp) = &rep.tmpfs_probe {
            if let (Some(d), Some(t), Some(dm)) = (
                tp.disk_warm_dev_median_s,
                tp.tmpfs_warm_dev_median_s,
                tp.delta_ms,
            ) {
                println!(
                    "- `tmpfs` dev warm edit probe: disk={:.3}s vs `/dev/shm`={:.3}s (saved {:+.1} ms)",
                    d, t, dm
                );
            }
        }

        println!(
            "\n**Gate 0.1 (`{}`)**: {:?} (active prelink: {:?})",
            rep.target, rep.gate_0_1_pass, rep.gate_0_1_active_prelink
        );
        for reason in &rep.gate_0_1_reasons {
            println!("  - {reason}");
        }
        println!("**Gate 0.2 (`{}`)**: {:?}", rep.target, rep.gate_0_2_pass);
        for reason in &rep.gate_0_2_reasons {
            println!("  - {reason}");
        }
        println!();
    }
}

// --- Zero-dependency RFC 8259 JSON serializer ---

fn jstr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn jopt_str(o: &Option<String>) -> String {
    match o {
        Some(s) => jstr(s),
        None => "null".into(),
    }
}

fn jopt_u64(o: Option<u64>) -> String {
    match o {
        Some(v) => v.to_string(),
        None => "null".into(),
    }
}

fn jopt_usize(o: Option<usize>) -> String {
    match o {
        Some(v) => v.to_string(),
        None => "null".into(),
    }
}

fn jopt_bool(o: Option<bool>) -> String {
    match o {
        Some(b) => b.to_string(),
        None => "null".into(),
    }
}

fn jf64(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.4}")
    } else {
        "null".into()
    }
}

fn jopt_f64(o: Option<f64>) -> String {
    match o {
        Some(v) => jf64(v),
        None => "null".into(),
    }
}

fn jf64_vec(vs: &[f64]) -> String {
    let inner: Vec<String> = vs.iter().map(|&v| jf64(v)).collect();
    format!("[{}]", inner.join(", "))
}

fn jstr_vec(vs: &[String]) -> String {
    let inner: Vec<String> = vs.iter().map(|s| jstr(s)).collect();
    format!("[{}]", inner.join(", "))
}

fn serialize_report_json(host: &HostInfo, reports: &[TargetReport]) -> String {
    let mut s = String::new();
    s.push_str("{\n");
    s.push_str("  \"schema_version\": 1,\n");
    s.push_str("  \"host\": {\n");
    s.push_str(&format!("    \"rustc_vv\": {},\n", jstr(&host.rustc_vv)));
    s.push_str(&format!("    \"cpus\": {},\n", host.cpus));
    s.push_str(&format!("    \"loadavg\": {},\n", jstr(&host.loadavg)));
    s.push_str(&format!("    \"timestamp_unix\": {},\n", host.timestamp_unix));
    s.push_str(&format!("    \"sccache_path\": {},\n", jopt_str(&host.sccache_path)));
    s.push_str(&format!("    \"corgi_path\": {},\n", jopt_str(&host.corgi_path)));
    s.push_str(&format!("    \"fastc_bin\": {},\n", jstr(&host.fastc_bin)));
    s.push_str(&format!("    \"fastc_available\": {}\n", host.fastc_available));
    s.push_str("  },\n");
    s.push_str("  \"targets\": [\n");

    for (ti, rep) in reports.iter().enumerate() {
        s.push_str("    {\n");
        s.push_str(&format!("      \"target\": {},\n", jstr(&rep.target)));
        s.push_str(&format!("      \"commit\": {},\n", jstr(&rep.commit)));
        s.push_str(&format!("      \"source_origin\": {},\n", jstr(&rep.source_origin)));
        s.push_str(&format!("      \"private_edit_label\": {},\n", jstr(&rep.private_edit_label)));
        s.push_str(&format!("      \"generic_edit_label\": {},\n", jstr(&rep.generic_edit_label)));

        s.push_str("      \"variants\": [\n");
        for (vi, v) in rep.variants.iter().enumerate() {
            s.push_str("        {\n");
            s.push_str(&format!("          \"id\": {},\n", jstr(&v.id)));
            s.push_str(&format!("          \"label\": {},\n", jstr(&v.label)));
            s.push_str(&format!("          \"command_desc\": {},\n", jstr(&v.command_desc)));
            s.push_str(&format!("          \"ok\": {},\n", v.ok));
            s.push_str(&format!("          \"error\": {},\n", jopt_str(&v.error)));
            s.push_str(&format!("          \"cold_s\": {},\n", jf64(v.cold_s)));
            s.push_str(&format!("          \"noop_s\": {},\n", jf64(v.noop_s)));
            s.push_str(&format!("          \"warm_private_median_s\": {},\n", jf64(v.warm_private_median_s)));
            s.push_str(&format!("          \"warm_private_samples_s\": {},\n", jf64_vec(&v.warm_private_samples_s)));
            s.push_str(&format!("          \"warm_generic_median_s\": {},\n", jf64(v.warm_generic_median_s)));
            s.push_str(&format!("          \"warm_generic_samples_s\": {},\n", jf64_vec(&v.warm_generic_samples_s)));
            s.push_str(&format!("          \"stripped_bytes\": {},\n", jopt_u64(v.stripped_bytes)));
            s.push_str(&format!("          \"notes\": {}\n", jopt_str(&v.notes)));
            s.push_str("        }");
            if vi + 1 < rep.variants.len() {
                s.push(',');
            }
            s.push('\n');
        }
        s.push_str("      ],\n");

        s.push_str("      \"runtime\": [\n");
        for (ri, r) in rep.runtime.iter().enumerate() {
            s.push_str("        {\n");
            s.push_str(&format!("          \"workload\": {},\n", jstr(&r.workload)));
            s.push_str(&format!("          \"variant_id\": {},\n", jstr(&r.variant_id)));
            s.push_str(&format!("          \"median_ms\": {},\n", jf64(r.median_ms)));
            s.push_str(&format!("          \"min_ms\": {},\n", jf64(r.min_ms)));
            s.push_str(&format!("          \"max_ms\": {},\n", jf64(r.max_ms)));
            s.push_str(&format!("          \"samples_ms\": {},\n", jf64_vec(&r.samples_ms)));
            s.push_str(&format!("          \"match_count\": {},\n", r.match_count));
            s.push_str(&format!(
                "          \"delta_pct_vs_stock_thinlto\": {},\n",
                jopt_f64(r.delta_pct_vs_stock_thinlto)
            ));
            s.push_str(&format!("          \"parity_ok\": {}\n", r.parity_ok));
            s.push_str("        }");
            if ri + 1 < rep.runtime.len() {
                s.push(',');
            }
            s.push('\n');
        }
        s.push_str("      ],\n");

        s.push_str("      \"tests\": [\n");
        for (tsi, t) in rep.tests.iter().enumerate() {
            s.push_str("        {\n");
            s.push_str(&format!("          \"variant_id\": {},\n", jstr(&t.variant_id)));
            s.push_str(&format!("          \"passed\": {},\n", t.passed));
            s.push_str(&format!("          \"duration_s\": {},\n", jf64(t.duration_s)));
            s.push_str(&format!(
                "          \"thinlto_entries_created\": {},\n",
                jopt_usize(t.thinlto_entries_created)
            ));
            s.push_str(&format!("          \"output_tail\": {}\n", jstr(&t.output_tail)));
            s.push_str("        }");
            if tsi + 1 < rep.tests.len() {
                s.push(',');
            }
            s.push('\n');
        }
        s.push_str("      ],\n");

        if let Some(tp) = &rep.tmpfs_probe {
            s.push_str("      \"tmpfs_probe\": {\n");
            s.push_str(&format!("        \"available\": {},\n", tp.available));
            s.push_str(&format!(
                "        \"disk_warm_dev_median_s\": {},\n",
                jopt_f64(tp.disk_warm_dev_median_s)
            ));
            s.push_str(&format!(
                "        \"tmpfs_warm_dev_median_s\": {},\n",
                jopt_f64(tp.tmpfs_warm_dev_median_s)
            ));
            s.push_str(&format!("        \"delta_ms\": {}\n", jopt_f64(tp.delta_ms)));
            s.push_str("      },\n");
        } else {
            s.push_str("      \"tmpfs_probe\": null,\n");
        }

        s.push_str(&format!("      \"gate_0_1_pass\": {},\n", jopt_bool(rep.gate_0_1_pass)));
        s.push_str(&format!(
            "      \"gate_0_1_active_prelink\": {},\n",
            jopt_str(&rep.gate_0_1_active_prelink)
        ));
        s.push_str(&format!(
            "      \"gate_0_1_reasons\": {},\n",
            jstr_vec(&rep.gate_0_1_reasons)
        ));
        s.push_str(&format!("      \"gate_0_2_pass\": {},\n", jopt_bool(rep.gate_0_2_pass)));
        s.push_str(&format!(
            "      \"gate_0_2_reasons\": {}\n",
            jstr_vec(&rep.gate_0_2_reasons)
        ));
        s.push_str("    }");
        if ti + 1 < reports.len() {
            s.push(',');
        }
        s.push('\n');
    }

    s.push_str("  ]\n");
    s.push_str("}\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_median() {
        assert!((median(&[3.0, 1.0, 2.0]) - 2.0).abs() < 1e-9);
        assert!((median(&[4.0, 1.0, 2.0, 3.0]) - 2.5).abs() < 1e-9);
    }

    #[test]
    fn test_json_escape() {
        assert_eq!(jstr("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
    }
}
