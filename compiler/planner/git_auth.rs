//! Fetch-scoped Git credential helper and deterministic Cargo git-cache normalization.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::net::IpAddr;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::plan::PlanEnv;
use crate::registry;
use crate::tar;

pub const DEFAULT_CREDENTIALS_PATH: &str = "/run/secrets/git-credentials";
pub const HELPER_SYMLINK_PATH: &str = "/tmp/git-credential-dagger";
pub const AUTH_HOME_DIR: &str = "/tmp/git-auth-home";
const BUNDLE_CHUNK_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitCredential {
    pub scheme: String,
    pub host: String,
    pub path: String,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CredentialRequest {
    pub protocol: String,
    pub host: Option<String>,
    pub path: Option<String>,
    pub username: Option<String>,
}

/// Temporary `HOME` with a `.gitconfig` pointing git and libgit2 at our credential helper.
/// Cleaned up automatically on drop so no config or helper symlink lingers in the container.
pub struct GitAuthHome {
    home_dir: PathBuf,
    helper_link: PathBuf,
}

impl GitAuthHome {
    pub fn setup() -> Result<Option<Self>, String> {
        Self::setup_with(
            Path::new(DEFAULT_CREDENTIALS_PATH),
            Path::new(AUTH_HOME_DIR),
            Path::new(HELPER_SYMLINK_PATH),
        )
    }

    fn setup_with(
        credentials_path: &Path,
        home_dir: &Path,
        helper_link: &Path,
    ) -> Result<Option<Self>, String> {
        if !credentials_path.is_file() {
            return Ok(None);
        }
        let target = env::current_exe().unwrap_or_else(|_| PathBuf::from("/w/planner"));
        let _ = fs::remove_file(helper_link);
        symlink(&target, helper_link)
            .map_err(|e| format!("symlink {}: {e}", helper_link.display()))?;

        let _ = fs::remove_dir_all(home_dir);
        fs::create_dir_all(home_dir)
            .map_err(|e| format!("mkdir {}: {e}", home_dir.display()))?;
        fs::set_permissions(home_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", home_dir.display()))?;

        let mut gitconfig = String::new();
        if let Some(orig_home) = env::var_os("HOME") {
            let orig_home = PathBuf::from(orig_home);
            if orig_home != home_dir {
                let orig_cfg = orig_home.join(".gitconfig");
                if orig_cfg.is_file() {
                    let escaped = escape_gitconfig_value(&orig_cfg.to_string_lossy());
                    gitconfig.push_str(&format!("[include]\n\tpath = \"{escaped}\"\n"));
                }
            }
        }
        let helper_escaped = escape_gitconfig_value(&helper_link.to_string_lossy());
        gitconfig.push_str(&format!(
            "[credential]\n\thelper =\n\thelper = \"{helper_escaped}\"\n\tuseHttpPath = true\n"
        ));

        let cfg_path = home_dir.join(".gitconfig");
        fs::write(&cfg_path, gitconfig.as_bytes())
            .map_err(|e| format!("write {}: {e}", cfg_path.display()))?;
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod {}: {e}", cfg_path.display()))?;

        Ok(Some(GitAuthHome {
            home_dir: home_dir.to_path_buf(),
            helper_link: helper_link.to_path_buf(),
        }))
    }

    pub fn apply(&self, cmd: &mut Command) {
        // libgit2 reads `$HOME/.gitconfig` (ignoring GIT_CONFIG_GLOBAL / GIT_CONFIG_COUNT),
        // while `git` CLI reads `$HOME/.gitconfig` too when no GIT_CONFIG_GLOBAL overrides it.
        cmd.env("HOME", &self.home_dir)
            .env_remove("GIT_CONFIG_GLOBAL")
            .env("GIT_TERMINAL_PROMPT", "0");
    }
}

impl Drop for GitAuthHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home_dir);
        let _ = fs::remove_file(&self.helper_link);
    }
}

fn escape_gitconfig_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn cmd_git_credential(args: &[OsString]) -> Result<(), String> {
    let action = args.first().and_then(|a| a.to_str()).unwrap_or("");
    if action != "get" {
        return Ok(());
    }
    let stdin = io::stdin();
    let req = read_credential_request(stdin.lock())?;
    let Ok(raw) = fs::read_to_string(DEFAULT_CREDENTIALS_PATH) else {
        return Ok(());
    };
    let creds = parse_credentials(&raw);
    if let Some(found) = match_credential(&creds, &req) {
        let mut out = io::stdout().lock();
        writeln!(out, "username={}", found.username)
            .map_err(|e| format!("write username: {e}"))?;
        writeln!(out, "password={}", found.password)
            .map_err(|e| format!("write password: {e}"))?;
    }
    Ok(())
}

pub(crate) fn read_credential_request<R: BufRead>(reader: R) -> Result<CredentialRequest, String> {
    let mut req = CredentialRequest::default();
    for line in reader.lines() {
        let line = line.map_err(|e| format!("read credential request: {e}"))?;
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            match key {
                "protocol" => req.protocol = value.to_string(),
                "host" if !value.is_empty() => req.host = Some(value.to_string()),
                "path" if !value.is_empty() => req.path = Some(value.to_string()),
                "username" if !value.is_empty() => req.username = Some(value.to_string()),
                _ => {}
            }
        }
    }
    Ok(req)
}

pub(crate) fn parse_credentials(raw: &str) -> Vec<GitCredential> {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();

    // Convenience shorthand: a single bare token (for example `env://GITHUB_TOKEN`)
    // authenticates strictly against `https://github.com` as `x-access-token`.
    if lines.len() == 1 {
        let only = lines[0];
        if !only.contains("://")
            && !only.contains('/')
            && !only.contains('@')
            && !only.bytes().any(|b| b.is_ascii_whitespace())
        {
            return vec![GitCredential {
                scheme: "https".to_string(),
                host: "github.com".to_string(),
                path: String::new(),
                username: "x-access-token".to_string(),
                password: only.to_string(),
            }];
        }
    }

    let mut out = Vec::new();
    for line in lines {
        if let Some(cred) = parse_credential_url(line) {
            out.push(cred);
        }
    }
    out
}

fn parse_credential_url(line: &str) -> Option<GitCredential> {
    let (scheme_raw, rest) = line.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (authority, path_raw) = match rest.split_once('/') {
        Some((a, p)) => (a, p),
        None => (rest, ""),
    };
    // Split on the last `@` so unencoded `@` in passwords stays in userinfo,
    // and split userinfo on the first `:` so unencoded `:` stays in password.
    let (userinfo, host_raw) = authority.rsplit_once('@')?;
    let (user_raw, pass_raw) = userinfo.split_once(':')?;
    let username = percent_decode(user_raw);
    let password = percent_decode(pass_raw);
    if username.is_empty()
        || password.is_empty()
        || username.contains(['\r', '\n'])
        || password.contains(['\r', '\n'])
    {
        return None;
    }
    let host = normalize_host(&scheme, host_raw)?;
    let path = path_raw.trim_matches('/').to_string();
    Some(GitCredential {
        scheme,
        host,
        path,
        username,
        password,
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_host(scheme: &str, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let stripped = match scheme {
        "https" => lowered.strip_suffix(":443").unwrap_or(&lowered),
        "http" => lowered.strip_suffix(":80").unwrap_or(&lowered),
        _ => &lowered,
    };
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn is_ip_host(host: &str) -> bool {
    if let Some(rest) = host.strip_prefix('[') {
        let Some((addr, _)) = rest.split_once(']') else {
            return false;
        };
        return addr.parse::<IpAddr>().is_ok();
    }
    let bare = host.split_once(':').map_or(host, |(h, _)| h);
    bare.parse::<IpAddr>().is_ok()
}

fn path_matches(cred_path: &str, req_path: Option<&str>) -> bool {
    if cred_path.is_empty() {
        return true;
    }
    let Some(req) = req_path else {
        return false;
    };
    let req_norm = req.trim_matches('/');
    req_norm == cred_path
        || req_norm.starts_with(&format!("{cred_path}/"))
        || req_norm.strip_suffix(".git") == Some(cred_path)
}

pub(crate) fn match_credential<'a>(
    creds: &'a [GitCredential],
    req: &CredentialRequest,
) -> Option<&'a GitCredential> {
    let protocol = req.protocol.to_ascii_lowercase();
    if protocol != "http" && protocol != "https" {
        return None;
    }
    let req_host = req
        .host
        .as_deref()
        .and_then(|h| normalize_host(&protocol, h));
    let req_user = req.username.as_deref().filter(|u| !u.is_empty());

    let mut best: Option<&'a GitCredential> = None;
    for cred in creds {
        if cred.scheme != protocol {
            continue;
        }
        let host_ok = match &req_host {
            Some(h) => cred.host == *h,
            // libgit2's git2-credentials uses Url::domain(), which omits `host` for raw IP
            // literals. Only allow IP-literal credentials in that fallback so domain credentials
            // can never leak to an IP endpoint.
            None => is_ip_host(&cred.host),
        };
        if !host_ok {
            continue;
        }
        if let Some(u) = req_user {
            if cred.username != u {
                continue;
            }
        }
        if !path_matches(&cred.path, req.path.as_deref()) {
            continue;
        }
        if best.is_none_or(|prev| cred.path.len() > prev.path.len()) {
            best = Some(cred);
        }
    }
    best
}

/// Normalize `$CARGO_HOME/git` and transient Cargo bookkeeping so two fetches of the same
/// locked commit with different credentials produce a byte-for-byte identical bundle that
/// still satisfies Cargo's offline/locked freshness checks (including git submodules).
pub fn normalize_git_cache(env_cfg: &PlanEnv) -> Result<(), String> {
    for transient in [".global-cache", ".package-cache", ".package-cache-mutate"] {
        let p = env_cfg.cargo_home.join(transient);
        if p.exists() {
            let _ = fs::remove_file(&p);
        }
    }

    let locked_revs: BTreeSet<String> = registry::locked_sources_with_sysroot(
        &env_cfg.source,
        &env_cfg.cwd,
        &env_cfg.cargo_home,
        env_cfg.sysroot.as_deref(),
    )
    .git_crates
    .into_iter()
    .map(|c| c.rev)
    .collect();

    let mut repo_commits: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    let db_root = env_cfg.cargo_home.join("git/db");
    if db_root.is_dir() {
        let mut repos: Vec<PathBuf> = fs::read_dir(&db_root)
            .map_err(|e| format!("read_dir {}: {e}", db_root.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        repos.sort();

        for repo in repos {
            let Some(repo_name) = repo.file_name().and_then(|n| n.to_str()).map(String::from)
            else {
                continue;
            };
            let mut matched: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            for rev in &locked_revs {
                if let Some(raw) = git_cat_commit(&repo, rev)? {
                    matched.insert(rev.clone(), raw);
                }
            }
            if matched.is_empty() {
                fs::remove_dir_all(&repo)
                    .map_err(|e| format!("remove stale git db {}: {e}", repo.display()))?;
                continue;
            }
            let clean = db_root.join(format!(".{repo_name}.clean"));
            let _ = fs::remove_dir_all(&clean);
            write_minimal_git_dir(&clean, true, "ref: refs/heads/master\n", &matched)?;
            fs::remove_dir_all(&repo)
                .map_err(|e| format!("remove git db {}: {e}", repo.display()))?;
            fs::rename(&clean, &repo)
                .map_err(|e| format!("replace git db {}: {e}", repo.display()))?;
            repo_commits.insert(repo_name, matched);
        }
    }

    let checkouts_root = env_cfg.cargo_home.join("git/checkouts");
    if checkouts_root.is_dir() {
        let mut repos: Vec<PathBuf> = fs::read_dir(&checkouts_root)
            .map_err(|e| format!("read_dir {}: {e}", checkouts_root.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        repos.sort();

        for repo_dir in repos {
            let Some(repo_name) = repo_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(commits) = repo_commits.get(repo_name) else {
                fs::remove_dir_all(&repo_dir)
                    .map_err(|e| format!("remove stale git checkout {}: {e}", repo_dir.display()))?;
                continue;
            };
            let mut checkouts: Vec<PathBuf> = fs::read_dir(&repo_dir)
                .map_err(|e| format!("read_dir {}: {e}", repo_dir.display()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            checkouts.sort();

            for checkout in checkouts {
                let Some(short_rev) = checkout.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let full_rev = git_rev_parse_head(&checkout)
                    .filter(|r| commits.contains_key(r))
                    .or_else(|| {
                        commits
                            .keys()
                            .find(|r| r.starts_with(short_rev))
                            .cloned()
                    });
                let Some(full_rev) = full_rev else {
                    fs::remove_dir_all(&checkout).map_err(|e| {
                        format!("remove stale git checkout {}: {e}", checkout.display())
                    })?;
                    continue;
                };
                let Some(raw_commit) = commits.get(&full_rev) else {
                    continue;
                };
                remove_all_dot_git(&checkout)?;
                let mut one = BTreeMap::new();
                one.insert(full_rev.clone(), raw_commit.clone());
                write_minimal_git_dir(
                    &checkout.join(".git"),
                    false,
                    &format!("{full_rev}\n"),
                    &one,
                )?;
            }
        }
    }

    Ok(())
}

fn git_cat_commit(git_dir: &Path, rev: &str) -> Result<Option<Vec<u8>>, String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["cat-file", "commit", rev])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("git cat-file commit {rev}: {e}"))?;
    if out.status.success() {
        Ok(Some(out.stdout))
    } else {
        Ok(None)
    }
}

fn git_rev_parse_head(checkout: &Path) -> Option<String> {
    let git_dir = checkout.join(".git");
    if !git_dir.exists() {
        return None;
    }
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["rev-parse", "HEAD"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let rev = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if rev.is_empty() {
        None
    } else {
        Some(rev)
    }
}

fn write_minimal_git_dir(
    git_dir: &Path,
    bare: bool,
    head_contents: &str,
    commits: &BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    fs::create_dir_all(git_dir.join("objects"))
        .map_err(|e| format!("mkdir {}/objects: {e}", git_dir.display()))?;
    fs::create_dir_all(git_dir.join(if bare { "refs/heads" } else { "refs" }))
        .map_err(|e| format!("mkdir {}/refs: {e}", git_dir.display()))?;
    fs::write(git_dir.join("HEAD"), head_contents.as_bytes())
        .map_err(|e| format!("write {}/HEAD: {e}", git_dir.display()))?;
    let cfg = format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = {}\n",
        if bare { "true" } else { "false" }
    );
    fs::write(git_dir.join("config"), cfg.as_bytes())
        .map_err(|e| format!("write {}/config: {e}", git_dir.display()))?;

    for (expected_rev, raw) in commits {
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn git hash-object: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(raw)
                .map_err(|e| format!("write git hash-object stdin: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wait git hash-object: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git hash-object failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let actual = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if &actual != expected_rev {
            return Err(format!(
                "git hash-object mismatch: expected {expected_rev}, got {actual}"
            ));
        }
    }
    Ok(())
}

fn remove_all_dot_git(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if entry.file_name() == ".git" {
                if ft.is_dir() {
                    fs::remove_dir_all(&p)
                        .map_err(|e| format!("remove {}: {e}", p.display()))?;
                } else {
                    fs::remove_file(&p)
                        .map_err(|e| format!("remove {}: {e}", p.display()))?;
                }
            } else if ft.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

/// Snapshot existing file paths under `$CARGO_HOME/registry/cache` before `cargo fetch`
/// so preloaded crates.io `.crate` archives are not re-serialized through the sealed bundle.
pub fn snapshot_registry_cache(cargo_home: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    let root = cargo_home.join("registry/cache");
    if !root.is_dir() {
        return files;
    }
    let mut stack = vec![root];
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
            } else if ft.is_file() {
                files.insert(p);
            }
        }
    }
    files
}

/// Package credential-free, normalized fetch outputs (git checkouts + minimal db, registry
/// sparse index, any newly downloaded non-preloaded `.crate` archives, and unlocked `Cargo.lock`)
/// into deterministic `gzip -n` base64 chunks so callers can reconstruct a secret-free,
/// content-addressed directory across credential rotations.
pub fn write_fetched_chunks(
    env_cfg: &PlanEnv,
    chunks_dir: &Path,
    preloaded_cache: &BTreeSet<PathBuf>,
    include_lockfile: bool,
) -> Result<(), String> {
    let mut paths = Vec::new();
    for candidate in [
        env_cfg.cargo_home.join("git"),
        env_cfg.cargo_home.join("registry/index"),
    ] {
        if candidate.exists() {
            paths.push(candidate.to_string_lossy().into_owned());
        }
    }
    for cached in snapshot_registry_cache(&env_cfg.cargo_home) {
        if !preloaded_cache.contains(&cached) {
            paths.push(cached.to_string_lossy().into_owned());
        }
    }
    if include_lockfile {
        let cwd_lock = env_cfg.cwd.join("Cargo.lock");
        let root_lock = env_cfg.source.join("Cargo.lock");
        let lock = if cwd_lock.is_file() {
            Some(cwd_lock)
        } else if root_lock.is_file() {
            Some(root_lock)
        } else {
            None
        };
        if let Some(lock_path) = lock {
            paths.push(lock_path.to_string_lossy().into_owned());
        }
    }
    paths.sort();

    let _ = fs::remove_dir_all(chunks_dir);
    fs::create_dir_all(chunks_dir)
        .map_err(|e| format!("mkdir {}: {e}", chunks_dir.display()))?;

    let tmp_tar = chunks_dir.join(".bundle.tar");
    tar::write_archive(&tmp_tar, &paths)
        .map_err(|e| format!("write bundle {}: {e}", tmp_tar.display()))?;

    let gz_out = Command::new("gzip")
        .args(["-n", "-1", "-c"])
        .arg(&tmp_tar)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("gzip bundle: {e}"))?;
    let _ = fs::remove_file(&tmp_tar);
    if !gz_out.status.success() {
        return Err(format!(
            "gzip bundle failed: {}",
            String::from_utf8_lossy(&gz_out.stderr).trim()
        ));
    }

    let compressed = gz_out.stdout;
    if compressed.is_empty() {
        fs::write(chunks_dir.join("chunk-0000"), b"")
            .map_err(|e| format!("write empty chunk: {e}"))?;
        return Ok(());
    }
    for (idx, chunk) in compressed.chunks(BUNDLE_CHUNK_BYTES).enumerate() {
        let encoded = base64_encode(chunk);
        let name = format!("chunk-{idx:04}");
        fs::write(chunks_dir.join(&name), encoded.as_bytes())
            .map_err(|e| format!("write {name}: {e}"))?;
    }
    Ok(())
}

/// Reconstruct and extract base64-encoded `gzip` tar chunks from `chunks_dir` into `/`.
pub fn unpack_fetched_chunks(chunks_dir: &Path) -> Result<(), String> {
    let mut names: Vec<PathBuf> = fs::read_dir(chunks_dir)
        .map_err(|e| format!("read_dir {}: {e}", chunks_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    names.sort();

    let mut tar_child = Command::new("tar")
        .args(["-xzf", "-", "-C", "/"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn tar -xzf: {e}"))?;
    {
        let mut stdin = tar_child
            .stdin
            .take()
            .ok_or_else(|| "tar stdin unavailable".to_string())?;
        let mut buf = String::new();
        for path in names {
            buf.clear();
            File::open(&path)
                .and_then(|mut f| f.read_to_string(&mut buf))
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            let decoded = base64_decode(&buf)?;
            stdin
                .write_all(&decoded)
                .map_err(|e| format!("write tar stdin: {e}"))?;
        }
    }
    let out = tar_child
        .wait_with_output()
        .map_err(|e| format!("wait tar -xzf: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar -xzf bundle failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut vals = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;
    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                0
            }
            _ => return Err(format!("invalid base64 byte {b}")),
        };
        if pad > 0 && b != b'=' {
            return Err("invalid base64 padding".to_string());
        }
        vals[count] = v;
        count += 1;
        if count == 4 {
            let triple = ((vals[0] as u32) << 18)
                | ((vals[1] as u32) << 12)
                | ((vals[2] as u32) << 6)
                | (vals[3] as u32);
            out.push(((triple >> 16) & 0xff) as u8);
            if pad < 2 {
                out.push(((triple >> 8) & 0xff) as u8);
            }
            if pad == 0 {
                out.push((triple & 0xff) as u8);
            }
            if pad > 2 {
                return Err("invalid base64 padding".to_string());
            }
            count = 0;
            pad = 0;
        }
    }
    if count != 0 {
        return Err("truncated base64 input".to_string());
    }
    Ok(out)
}
