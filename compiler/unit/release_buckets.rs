use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::json::{push_json_str, Parser};
use crate::{install_reads_symlinks_path, mkdir_all, unpack_view_tar, write_file};

pub const CAPTURE_DIR_VAR: &str = "RB_CAPTURE_DIR";
pub const CAPTURE_LD_DIR_VAR: &str = "RB_CAPTURE_LD_DIR";
pub const UNIT_OUT_VAR: &str = "RB_UNIT_OUT";
pub const CAPTURE_CC_PATH: &str = "/tmp/rb-cap/capture-cc";
pub const CAPTURE_LD_DIR: &str = "/tmp/rb-cap/ld";
pub const STATELESS_INCR_DIR: &str = "/tmp/rb-inc";
pub const STATELESS_INCR_ARG: &str = "incremental=/tmp/rb-inc";
pub const STATELESS_INCR_FLAG: &str = "-Cincremental=/tmp/rb-inc";
const DEFAULT_THINLTO_JOBS: usize = 2;
const MAX_CGUS_PER_BUCKET: usize = 16;
const INLINE_LIB_MAX_CGUS: usize = 48;

/// Intercept `argv[0]` when `/w/unit` is symlinked as `capture-cc`, `ld.lld`, or `ld`.
pub fn maybe_run_capture_shim(args: &[String]) -> Option<Result<i32, String>> {
    let prog = Path::new(args.first()?.as_str())
        .file_name()
        .and_then(|s| s.to_str())?;
    match prog {
        "capture-cc" => Some(run_capture_cc(&args[1..])),
        "ld.lld" | "ld" if env::var_os(CAPTURE_DIR_VAR).is_some() => {
            Some(run_capture_ld(&args[1..]))
        }
        _ => None,
    }
}

pub fn setup_capture_shims() -> Result<(), String> {
    mkdir_all(CAPTURE_LD_DIR)?;
    let self_bin = env::current_exe().unwrap_or_else(|_| PathBuf::from("/w/unit"));
    for link in [
        Path::new(CAPTURE_CC_PATH),
        Path::new("/tmp/rb-cap/ld/ld.lld"),
        Path::new("/tmp/rb-cap/ld/ld"),
    ] {
        let _ = fs::remove_file(link);
        std::os::unix::fs::symlink(&self_bin, link)
            .map_err(|e| format!("symlink {} -> {}: {e}", link.display(), self_bin.display()))?;
    }
    Ok(())
}

fn run_capture_cc(args: &[String]) -> Result<i32, String> {
    let ld_dir = env::var(CAPTURE_LD_DIR_VAR).unwrap_or_else(|_| CAPTURE_LD_DIR.to_string());
    let status = Command::new("cc")
        .arg(format!("-B{ld_dir}"))
        .arg("-fuse-ld=lld")
        .args(args)
        .status()
        .map_err(|e| format!("spawn cc: {e}"))?;
    Ok(status.code().unwrap_or(1))
}

pub fn is_llvm_bitcode(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && (&bytes[..4] == b"BC\xc0\xde" || &bytes[..4] == b"\xde\xc0\x17\x0b")
}

fn expand_response_files(args: &[String], depth: usize) -> Result<Vec<String>, String> {
    if depth > 8 {
        return Err("linker @response-file nesting depth exceeded".to_string());
    }
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if let Some(rsp_path) = arg.strip_prefix('@') {
            if !rsp_path.is_empty() && Path::new(rsp_path).is_file() {
                let text = fs::read_to_string(rsp_path)
                    .map_err(|e| format!("read response file {rsp_path}: {e}"))?;
                let parsed = parse_response_file(&text);
                let nested = expand_response_files(&parsed, depth + 1)?;
                out.extend(nested);
                continue;
            }
        }
        out.push(arg.clone());
    }
    Ok(out)
}

fn parse_response_file(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    in_token = true;
                    cur.push(c);
                }
            },
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn is_ephemeral_file(path: &Path, unit_out: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let s = path.to_string_lossy();
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if s.starts_with("/tmp/") {
        return true;
    }
    if !unit_out.is_empty() && (s.starts_with(&format!("{unit_out}/")) || s == unit_out) {
        return true;
    }
    name.ends_with(".rcgu.o") || name == "symbols.o"
}

fn is_ephemeral_dir(path: &Path, unit_out: &str) -> bool {
    let s = path.to_string_lossy();
    if s.starts_with("/tmp/") {
        return true;
    }
    if !unit_out.is_empty() && s.starts_with(&format!("{unit_out}/")) {
        return true;
    }
    s.ends_with("/raw-dylibs") && s.contains("rustc")
}

fn unique_dest_name(used: &mut BTreeSet<String>, base: &str) -> String {
    let clean = if base.is_empty() { "obj.o" } else { base };
    if used.insert(clean.to_string()) {
        return clean.to_string();
    }
    let mut n = 1usize;
    loop {
        let candidate = format!("{n:03}_{clean}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn split_eq_script_flag(arg: &str) -> Option<(&str, &str)> {
    for prefix in ["--version-script", "--dynamic-list", "--script"] {
        if let Some(rest) = arg.strip_prefix(prefix) {
            if let Some(val) = rest.strip_prefix('=') {
                return Some((prefix, val));
            }
        }
    }
    None
}

fn copy_dir_files_if_nonempty(src: &Path, dst: &Path) -> Result<bool, String> {
    let Ok(entries) = fs::read_dir(src) else {
        return Ok(false);
    };
    let mut copied = false;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if !copied {
                mkdir_all(dst)?;
                copied = true;
            }
            if let Some(name) = p.file_name() {
                fs::copy(&p, dst.join(name))
                    .map_err(|e| format!("copy {}: {e}", p.display()))?;
            }
        }
    }
    Ok(copied)
}

fn capture_ld_args(
    expanded: &[String],
    unit_out: &str,
    bc_dir: &Path,
    native_dir: &Path,
    raw_dylibs_dir: &Path,
) -> Result<CaptureSpec, String> {
    let mut used_bc = BTreeSet::new();
    let mut used_native = BTreeSet::new();
    let mut captured_args: Vec<String> = Vec::with_capacity(expanded.len());
    let mut output_path = String::new();
    let mut opt_level = String::new();
    let mut has_raw_dylibs = false;

    let mut i = 0;
    while i < expanded.len() {
        let arg = &expanded[i];
        if arg == "-plugin" {
            i += 2;
            continue;
        }
        if let Some(opt) = arg.strip_prefix("-plugin-opt=") {
            if let Some(lvl) = opt.strip_prefix('O') {
                if matches!(lvl, "0" | "1" | "2" | "3") {
                    opt_level = lvl.to_string();
                }
            }
            i += 1;
            continue;
        }
        if arg == "-o" && i + 1 < expanded.len() {
            output_path = expanded[i + 1].clone();
            i += 2;
            continue;
        }
        if let Some(out) = arg.strip_prefix("-o") {
            if !out.is_empty() && !out.starts_with('-') {
                output_path = out.to_string();
                i += 1;
                continue;
            }
        }
        if arg == "-L" && i + 1 < expanded.len() {
            let dir_path = Path::new(&expanded[i + 1]);
            if is_ephemeral_dir(dir_path, unit_out) {
                if copy_dir_files_if_nonempty(dir_path, raw_dylibs_dir)? {
                    has_raw_dylibs = true;
                    captured_args.push("-L@RAW_DYLIBS".to_string());
                }
                i += 2;
                continue;
            }
            captured_args.push(arg.clone());
            captured_args.push(expanded[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(dir_str) = arg.strip_prefix("-L") {
            if !dir_str.is_empty() {
                let dir_path = Path::new(dir_str);
                if is_ephemeral_dir(dir_path, unit_out) {
                    if copy_dir_files_if_nonempty(dir_path, raw_dylibs_dir)? {
                        has_raw_dylibs = true;
                        captured_args.push("-L@RAW_DYLIBS".to_string());
                    }
                    i += 1;
                    continue;
                }
            }
        }
        if matches!(
            arg.as_str(),
            "--version-script" | "--dynamic-list" | "-T" | "--script"
        ) && i + 1 < expanded.len()
        {
            let p = Path::new(&expanded[i + 1]);
            if is_ephemeral_file(p, unit_out) {
                let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("script");
                let name = unique_dest_name(&mut used_native, base);
                fs::copy(p, native_dir.join(&name))
                    .map_err(|e| format!("copy {}: {e}", p.display()))?;
                captured_args.push(arg.clone());
                captured_args.push(format!("@NATIVE/{name}"));
                i += 2;
                continue;
            }
        }
        if let Some(script_path) = arg.strip_prefix("-T") {
            if !script_path.is_empty() {
                let p = Path::new(script_path);
                if is_ephemeral_file(p, unit_out) {
                    let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("script");
                    let name = unique_dest_name(&mut used_native, base);
                    fs::copy(p, native_dir.join(&name))
                        .map_err(|e| format!("copy {}: {e}", p.display()))?;
                    captured_args.push(format!("-T@NATIVE/{name}"));
                    i += 1;
                    continue;
                }
            }
        }
        if let Some((flag, val)) = split_eq_script_flag(arg) {
            let p = Path::new(val);
            if is_ephemeral_file(p, unit_out) {
                let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("script");
                let name = unique_dest_name(&mut used_native, base);
                fs::copy(p, native_dir.join(&name))
                    .map_err(|e| format!("copy {}: {e}", p.display()))?;
                captured_args.push(format!("{flag}=@NATIVE/{name}"));
                i += 1;
                continue;
            }
        }
        if !arg.starts_with('-') {
            let p = Path::new(arg);
            if is_ephemeral_file(p, unit_out) {
                let bytes = fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))?;
                let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("obj.o");
                if is_llvm_bitcode(&bytes) {
                    let name = unique_dest_name(&mut used_bc, base);
                    write_file(bc_dir.join(&name), &bytes)?;
                    captured_args.push(format!("@BC/{name}"));
                } else {
                    let name = unique_dest_name(&mut used_native, base);
                    write_file(native_dir.join(&name), &bytes)?;
                    captured_args.push(format!("@NATIVE/{name}"));
                }
                i += 1;
                continue;
            }
        }
        captured_args.push(arg.clone());
        i += 1;
    }

    if output_path.is_empty() {
        return Err("capture-ld: linker arguments did not specify -o <output>".to_string());
    }
    Ok(CaptureSpec {
        output_path,
        opt_level,
        has_raw_dylibs,
        args: captured_args,
    })
}

fn run_capture_ld(raw_args: &[String]) -> Result<i32, String> {
    let cap_dir = env::var(CAPTURE_DIR_VAR).map_err(|_| format!("missing {CAPTURE_DIR_VAR}"))?;
    let unit_out = env::var(UNIT_OUT_VAR).unwrap_or_default();
    let expanded = expand_response_files(raw_args, 0)?;

    let bc_dir = Path::new(&cap_dir).join("bc");
    let native_dir = Path::new(&cap_dir).join("native");
    let raw_dylibs_dir = Path::new(&cap_dir).join("raw-dylibs");
    mkdir_all(&bc_dir)?;
    mkdir_all(&native_dir)?;

    let spec = capture_ld_args(&expanded, &unit_out, &bc_dir, &native_dir, &raw_dylibs_dir)?;
    if let Some(parent) = Path::new(&spec.output_path).parent() {
        mkdir_all(parent)?;
    }
    write_file(&spec.output_path, b"")?;

    let mut json = String::new();
    json.push_str("{\"outputPath\":");
    push_json_str(&mut json, &spec.output_path);
    json.push_str(",\"optLevel\":");
    push_json_str(&mut json, &spec.opt_level);
    json.push_str(&format!(",\"hasRawDylibs\":{},\"args\":[", spec.has_raw_dylibs));
    for (idx, a) in spec.args.iter().enumerate() {
        if idx > 0 {
            json.push(',');
        }
        push_json_str(&mut json, a);
    }
    json.push_str("]}\n");
    write_file(Path::new(&cap_dir).join("capture.json"), json.as_bytes())?;
    Ok(0)
}

fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn is_lower_alnum(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn sanitize_id(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "shared".to_string()
    } else {
        out
    }
}

/// Strip the random per-session token from stateless incremental `.rcgu.o` names
/// (`<crate>[-<extra>].<stable_mod_hash>.<session_tok>.rcgu.o` -> `m.<stable_mod_hash>.o`)
/// so identical modules keep identical archive filenames across commits.
pub fn canonical_cgu_name(orig: &str, shim_idx: &mut usize, used: &mut BTreeSet<String>) -> String {
    let base = Path::new(orig)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(orig);
    if let Some(stem) = base.strip_suffix(".rcgu.o") {
        if let Some((_, num_str)) = stem.rsplit_once("-cgu.") {
            if let Ok(num) = num_str.parse::<usize>() {
                let candidate = format!("cgu.{num:03}.o");
                if used.insert(candidate.clone()) {
                    return candidate;
                }
            }
        }
        if let Some((prefix, session_tok)) = stem.rsplit_once('.') {
            if (4..=12).contains(&session_tok.len()) && is_lower_alnum(session_tok) {
                if let Some((_, mod_hash)) = prefix.rsplit_once('.') {
                    if (15..=35).contains(&mod_hash.len()) && is_lower_alnum(mod_hash) {
                        let candidate = format!("m.{mod_hash}.o");
                        if used.insert(candidate.clone()) {
                            return candidate;
                        }
                    }
                }
            }
        }
        let idx = *shim_idx;
        *shim_idx += 1;
        let candidate = format!("shim.{idx:03}.o");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unique_dest_name(used, base)
}

fn parse_len_prefixed_ident(data: &[u8], pos: usize) -> Option<(&str, usize)> {
    let mut i = pos;
    let mut len: usize = 0;
    let mut digits = 0usize;
    while i < data.len() && data[i].is_ascii_digit() && digits < 4 {
        len = len * 10 + (data[i] - b'0') as usize;
        i += 1;
        digits += 1;
    }
    if digits == 0 || len == 0 || len > 128 || i + len > data.len() {
        return None;
    }
    let slice = &data[i..i + len];
    if !slice.iter().all(|&b| is_ident_char(b)) {
        return None;
    }
    if !(slice[0].is_ascii_lowercase() || slice[0] == b'_') {
        return None;
    }
    let s = std::str::from_utf8(slice).ok()?;
    Some((s, i + len))
}

/// Scan LLVM bitcode `STRTAB_BLOCK` bytes for Rust v0 and legacy mangled symbols belonging
/// to `crate_name`, returning the dominant top-level module name (or `"_shared_generic"`).
pub fn extract_dominant_module(bitcode: &[u8], crate_name: &str) -> String {
    if crate_name.is_empty() || bitcode.len() < crate_name.len() + 4 {
        return "_shared_generic".to_string();
    }
    let needle = format!("{}{}", crate_name.len(), crate_name);
    let nb = needle.as_bytes();

    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut pos = 0usize;
    while pos + nb.len() < bitcode.len() {
        let Some(rel) = bitcode[pos..].windows(nb.len()).position(|w| w == nb) else {
            break;
        };
        let hit = pos + rel;
        pos = hit + nb.len();

        let is_legacy = hit >= 3 && &bitcode[hit - 3..hit] == b"_ZN";
        let is_v0 = if !is_legacy && hit >= 1 {
            if bitcode[hit - 1] == b'C' {
                true
            } else if bitcode[hit - 1] == b'_' {
                let mut found_cs = false;
                let max_back = (hit - 1).min(24);
                for delta in 2..=max_back {
                    let idx = (hit - 1) - delta;
                    if bitcode[idx] == b'C' && bitcode[idx + 1] == b's' {
                        if bitcode[idx + 2..hit - 1]
                            .iter()
                            .all(|&b| b.is_ascii_alphanumeric())
                        {
                            found_cs = true;
                        }
                        break;
                    }
                    if !bitcode[idx].is_ascii_alphanumeric() {
                        break;
                    }
                }
                found_cs
            } else {
                false
            }
        } else {
            false
        };
        if !is_legacy && !is_v0 {
            continue;
        }

        let Some((seg1, next_pos)) = parse_len_prefixed_ident(bitcode, pos) else {
            continue;
        };
        let has_child = next_pos < bitcode.len() && bitcode[next_pos].is_ascii_digit();
        let group = if has_child {
            sanitize_id(seg1)
        } else {
            "_root".to_string()
        };
        if group.len() == 17
            && group.starts_with('h')
            && group[1..].bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let entry = counts.entry(group).or_insert((0, hit));
        entry.0 += 1;
    }

    let mut best: Option<(String, usize, usize)> = None;
    for (name, (cnt, first)) in counts {
        let replace = match &best {
            None => true,
            Some((bname, bcnt, bfirst)) => {
                let cur_is_mod = name != "_root";
                let best_is_mod = bname != "_root";
                if cur_is_mod != best_is_mod {
                    cur_is_mod
                } else if cnt != *bcnt {
                    cnt > *bcnt
                } else {
                    first < *bfirst
                }
            }
        };
        if replace {
            best = Some((name, cnt, first));
        }
    }
    best.map_or_else(|| "_shared_generic".to_string(), |(n, _, _)| n)
}

/// Coarse step-function sub-bucket count so each bucket holds ~16 CGUs on average
/// without re-sharding unrelated CGUs when a module grows by one or two CGUs.
pub fn sub_bucket_count(group_len: usize) -> usize {
    match group_len {
        0 => 0,
        1..=MAX_CGUS_PER_BUCKET => 1,
        17..=32 => 2,
        33..=64 => 4,
        65..=128 => 8,
        _ => 12,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleBucket {
    pub id: String,
    pub cgus: Vec<String>,
}

pub fn allocate_module_buckets(items: &[(String, String)]) -> Vec<ModuleBucket> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut by_mod: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (canon, mod_name) in items {
        by_mod
            .entry(sanitize_id(mod_name))
            .or_default()
            .push(canon.clone());
    }
    for list in by_mod.values_mut() {
        list.sort();
    }

    let small_mods: Vec<String> = by_mod
        .iter()
        .filter(|(k, v)| k.as_str() != "_shared_generic" && v.len() < 4)
        .map(|(k, _)| k.clone())
        .collect();
    if small_mods.len() > 8 {
        let mut tiny_cgus = Vec::new();
        for m in small_mods {
            if let Some(list) = by_mod.remove(&m) {
                tiny_cgus.extend(list);
            }
        }
        tiny_cgus.sort();
        by_mod
            .entry("_misc".to_string())
            .or_default()
            .extend(tiny_cgus);
        if let Some(v) = by_mod.get_mut("_misc") {
            v.sort();
        }
    }

    let mut buckets = Vec::new();
    for (mod_name, cgus) in by_mod {
        let bcount = sub_bucket_count(cgus.len()).min(cgus.len()).max(1);
        let is_per_module = cgus.iter().any(|c| c.starts_with("m."));
        let mut shards: Vec<Vec<String>> = vec![Vec::new(); bcount];
        for (idx, cgu) in cgus.iter().enumerate() {
            let shard = if bcount == 1 {
                0
            } else if is_per_module {
                (fnv1a64(cgu) as usize) % bcount
            } else {
                (idx * bcount) / cgus.len()
            };
            shards[shard].push(cgu.clone());
        }
        for (shard_idx, mut shard) in shards.into_iter().enumerate() {
            if shard.is_empty() {
                continue;
            }
            shard.sort();
            buckets.push(ModuleBucket {
                id: format!("{mod_name}-{shard_idx:02}"),
                cgus: shard,
            });
        }
    }
    buckets.sort_by(|a, b| a.id.cmp(&b.id));
    buckets
}

pub fn resolve_thinlto_jobs(env_override: Option<&str>) -> usize {
    env_override
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_THINLTO_JOBS)
}

fn run_lld_relocatable(
    rust_lld: &Path,
    opt_level: &str,
    bc_paths: &[PathBuf],
    out_obj: &Path,
) -> Result<(), String> {
    let jobs = resolve_thinlto_jobs(env::var("RB_THINLTO_JOBS").ok().as_deref());
    let lvl = if matches!(opt_level, "0" | "1" | "2" | "3") {
        opt_level
    } else {
        "3"
    };
    let status = Command::new(rust_lld)
        .arg("-flavor")
        .arg("gnu")
        .arg("-r")
        .arg(format!("--lto-O{lvl}"))
        .arg(format!("--lto-CGO{lvl}"))
        .arg(format!("--thinlto-jobs={jobs}"))
        .args(["-mllvm", "-function-sections", "-mllvm", "-data-sections"])
        .args(bc_paths)
        .arg("-o")
        .arg(out_obj)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("spawn {}: {e}", rust_lld.display()))?;
    if !status.success() {
        return Err(format!("rust-lld -r failed with {status}"));
    }
    Ok(())
}

fn find_rust_lld(target_triple: &str) -> Result<PathBuf, String> {
    let out = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("rustc --print sysroot: {e}"))?;
    if !out.status.success() {
        return Err("rustc --print sysroot failed".to_string());
    }
    let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let triple = if target_triple.is_empty() || target_triple == "-" {
        detect_host_triple()?
    } else {
        target_triple.to_string()
    };
    let direct = PathBuf::from(&sysroot)
        .join("lib/rustlib")
        .join(&triple)
        .join("bin/rust-lld");
    if direct.is_file() {
        return Ok(direct);
    }
    Err(format!("bundled rust-lld not found at {}", direct.display()))
}

fn detect_host_triple() -> Result<String, String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .map_err(|e| format!("rustc -vV: {e}"))?;
    if !out.status.success() {
        return Err("rustc -vV failed".to_string());
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(host) = line.strip_prefix("host:") {
            let trimmed = host.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err("could not detect host triple from rustc -vV".to_string())
}

fn crate_name_from_argv(argv: &[String]) -> String {
    for i in 0..argv.len() {
        if argv[i] == "--crate-name" && i + 1 < argv.len() {
            return argv[i + 1].clone();
        }
        if let Some(v) = argv[i].strip_prefix("--crate-name=") {
            return v.to_string();
        }
    }
    String::new()
}

fn opt_level_from_argv(argv: &[String]) -> String {
    let mut lvl = "3".to_string();
    for i in 0..argv.len() {
        let a = &argv[i];
        let opt = if (a == "-C" || a == "--codegen") && i + 1 < argv.len() {
            Some(argv[i + 1].as_str())
        } else if let Some(rest) = a.strip_prefix("-C") {
            Some(rest)
        } else {
            a.strip_prefix("--codegen=")
        };
        if let Some(o) = opt {
            if let Some(v) = o.strip_prefix("opt-level=") {
                lvl = v.to_string();
            }
        }
    }
    lvl
}

/// Assign unique archive member names to native `.rlib` members so archives bundling
/// duplicate basenames (for example C static libraries with multiple `util.o` objects)
/// never overwrite each other or collide with metadata or compiled bucket objects.
fn deduplicate_native_members(
    native_members: &[(String, Vec<u8>)],
    reserved: &BTreeSet<String>,
) -> Vec<(String, Vec<u8>)> {
    let mut used = reserved.clone();
    let mut out = Vec::with_capacity(native_members.len());
    for (name, bytes) in native_members {
        let safe = sanitize_member_name(name);
        let unique = unique_dest_name(&mut used, &safe);
        out.push((unique, bytes.clone()));
    }
    out
}

/// Finalize a workspace library after frontend bitcode emission:
/// - `<= 48` bitcode CGUs: compile inline via `rust-lld -r`, repack native `.rlib` via `ar rcsD`,
///   and return `Ok(true)` so Stage 2/3 can be skipped completely.
/// - `> 48` bitcode CGUs: emit module-coherent bucket tars + `bucket-meta.tar` +
///   `bucket-manifest.json` and return `Ok(false)`.
pub fn finalize_bucket_lib(out_dir: &Path, argv: &[String]) -> Result<bool, String> {
    let crate_name = crate_name_from_argv(argv);
    let opt_level = opt_level_from_argv(argv);
    let target_triple = detect_host_triple()?;

    let mut rlib_path: Option<PathBuf> = None;
    let mut top_rmetas: Vec<(String, Vec<u8>)> = Vec::new();
    if let Ok(entries) = fs::read_dir(out_dir) {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if !p.is_file() {
                continue;
            }
            match p.extension().and_then(|e| e.to_str()) {
                Some("rlib") if rlib_path.is_none() => rlib_path = Some(p),
                Some("rmeta") => {
                    if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                        let bytes =
                            fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
                        top_rmetas.push((name.to_string(), bytes));
                    }
                }
                _ => {}
            }
        }
    }

    let Some(rlib) = rlib_path else {
        write_file(
            out_dir.join("bucket-manifest.json"),
            b"{\"inline\":true,\"buckets\":[]}\n",
        )?;
        return Ok(true);
    };
    let rlib_name = rlib
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid rlib path {}", rlib.display()))?
        .to_string();

    let all_members = extract_all_rlib_members(&rlib)?;
    let mut meta_members: Vec<(String, Vec<u8>)> = Vec::new();
    let mut native_members: Vec<(String, Vec<u8>)> = Vec::new();
    let mut bc_members: Vec<(String, String, Vec<u8>)> = Vec::new();
    let mut used_canon = BTreeSet::new();
    let mut shim_idx = 0usize;

    for (mname, bytes) in all_members {
        if mname == "lib.rmeta" || mname == "lib.rmeta-link" {
            meta_members.push((mname, bytes));
        } else if mname.ends_with(".o") && is_llvm_bitcode(&bytes) {
            let canon = canonical_cgu_name(&mname, &mut shim_idx, &mut used_canon);
            let dom_mod = extract_dominant_module(&bytes, &crate_name);
            bc_members.push((canon, dom_mod, bytes));
        } else {
            native_members.push((mname, bytes));
        }
    }

    if bc_members.is_empty() {
        write_file(
            out_dir.join("bucket-manifest.json"),
            b"{\"inline\":true,\"buckets\":[]}\n",
        )?;
        return Ok(true);
    }

    let mut reserved: BTreeSet<String> = meta_members.iter().map(|(n, _)| n.clone()).collect();
    reserved.insert("lib.rmeta".to_string());
    reserved.insert("lib.rmeta-link".to_string());

    if bc_members.len() <= INLINE_LIB_MAX_CGUS {
        let work = Path::new("/tmp/rb-inline");
        let _ = fs::remove_dir_all(work);
        mkdir_all(work)?;
        let mut bc_paths = Vec::with_capacity(bc_members.len());
        bc_members.sort_by(|a, b| a.0.cmp(&b.0));
        for (canon, _, bytes) in &bc_members {
            let p = work.join(canon);
            write_file(&p, bytes)?;
            bc_paths.push(p);
        }
        let rust_lld = find_rust_lld(&target_triple)?;
        let bucket_obj = work.join("bucket_00.o");
        run_lld_relocatable(&rust_lld, &opt_level, &bc_paths, &bucket_obj)?;

        reserved.insert("bucket_00.o".to_string());
        let deduped_native = deduplicate_native_members(&native_members, &reserved);

        let pack_dir = work.join("pack");
        mkdir_all(&pack_dir)?;
        let mut ar_inputs: Vec<String> = Vec::new();
        for (name, bytes) in &meta_members {
            write_file(pack_dir.join(name), bytes)?;
            ar_inputs.push(name.clone());
        }
        for (name, bytes) in &deduped_native {
            write_file(pack_dir.join(name), bytes)?;
            ar_inputs.push(name.clone());
        }
        fs::copy(&bucket_obj, pack_dir.join("bucket_00.o"))
            .map_err(|e| format!("copy bucket_00.o: {e}"))?;
        ar_inputs.push("bucket_00.o".to_string());

        let _ = fs::remove_file(&rlib);
        run_ar_pack(&pack_dir, &rlib, &ar_inputs)?;
        let _ = fs::remove_dir_all(work);
        write_file(
            out_dir.join("bucket-manifest.json"),
            b"{\"inline\":true,\"buckets\":[]}\n",
        )?;
        return Ok(true);
    }

    let bc_by_canon: BTreeMap<String, Vec<u8>> = bc_members
        .iter()
        .map(|(c, _, b)| (c.clone(), b.clone()))
        .collect();
    let pairs: Vec<(String, String)> = bc_members
        .iter()
        .map(|(c, m, _)| (c.clone(), m.clone()))
        .collect();
    let buckets = allocate_module_buckets(&pairs);

    let buckets_dir = out_dir.join("buckets");
    mkdir_all(&buckets_dir)?;
    for b in &buckets {
        reserved.insert(format!("{}.o", b.id));
        write_bucket_tar(
            &buckets_dir.join(format!("{}.tar", b.id)),
            &opt_level,
            &target_triple,
            &b.cgus,
            &bc_by_canon,
        )?;
    }

    let deduped_native = deduplicate_native_members(&native_members, &reserved);
    let mut meta_entries: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, bytes) in meta_members {
        meta_entries.push((format!("ar/{name}"), bytes));
    }
    for (name, bytes) in deduped_native {
        meta_entries.push((format!("ar/{name}"), bytes));
    }
    for (name, bytes) in top_rmetas {
        meta_entries.push((format!("top/{name}"), bytes));
    }
    meta_entries.sort_by(|a, b| a.0.cmp(&b.0));
    write_deterministic_tar(&out_dir.join("bucket-meta.tar"), &meta_entries)?;

    // Drop the raw bitcode archive so the overlay snapshot only stores compact bucket tars.
    let _ = fs::remove_file(&rlib);

    write_manifest_json(
        &out_dir.join("bucket-manifest.json"),
        false,
        &rlib_name,
        &buckets,
    )?;
    Ok(false)
}

fn rewrite_final_link_args(cap_args: &[String], buckets: &[ModuleBucket]) -> Vec<String> {
    let mut final_args: Vec<String> = Vec::with_capacity(cap_args.len() + buckets.len());
    let mut spliced_buckets = false;
    for arg in cap_args {
        if arg.starts_with("@BC/") {
            if !spliced_buckets {
                spliced_buckets = true;
                for b in buckets {
                    final_args.push(format!("/rb/buckets/{}.o", b.id));
                }
            }
            continue;
        }
        if let Some(name) = arg.strip_prefix("@NATIVE/") {
            final_args.push(format!("/rb/native/bin/{name}"));
            continue;
        }
        if let Some(name) = arg.strip_prefix("-T@NATIVE/") {
            final_args.push(format!("-T/rb/native/bin/{name}"));
            continue;
        }
        if let Some((flag, name)) = arg.split_once("=@NATIVE/") {
            final_args.push(format!("{flag}=/rb/native/bin/{name}"));
            continue;
        }
        if arg == "-L@RAW_DYLIBS" {
            final_args.push("-L/rb/native/raw-dylibs".to_string());
            continue;
        }
        final_args.push(arg.clone());
    }
    if !spliced_buckets {
        for b in buckets {
            final_args.push(format!("/rb/buckets/{}.o", b.id));
        }
    }
    final_args
}

/// Finalize a workspace binary after frontend bitcode capture:
/// splits captured bitcode CGUs into module-coherent bucket tars, packs native objects,
/// records `bucket-link.json` (including `cwd`), and removes raw capture scratch.
pub fn finalize_bucket_bin(out_dir: &Path, argv: &[String], cwd: &str) -> Result<(), String> {
    let crate_name = crate_name_from_argv(argv);
    let opt_level_argv = opt_level_from_argv(argv);
    let target_triple = detect_host_triple()?;

    let cap_dir = out_dir.join("bucket-capture");
    let cap_text = fs::read_to_string(cap_dir.join("capture.json"))
        .map_err(|e| format!("read bucket-capture/capture.json: {e}"))?;
    let cap = parse_capture_json(&cap_text)?;
    let opt_level = if !opt_level_argv.is_empty() {
        opt_level_argv.as_str()
    } else if !cap.opt_level.is_empty() {
        cap.opt_level.as_str()
    } else {
        "3"
    };

    let mut raw_bc_names: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(cap_dir.join("bc")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    raw_bc_names.push(name.to_string());
                }
            }
        }
    }
    raw_bc_names.sort();

    let mut used_canon = BTreeSet::new();
    let mut shim_idx = 0usize;
    let mut bc_by_canon: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(raw_bc_names.len());
    for orig in &raw_bc_names {
        let bytes = fs::read(cap_dir.join("bc").join(orig))
            .map_err(|e| format!("read captured bc/{orig}: {e}"))?;
        let canon = canonical_cgu_name(orig, &mut shim_idx, &mut used_canon);
        let dom_mod = extract_dominant_module(&bytes, &crate_name);
        pairs.push((canon.clone(), dom_mod));
        bc_by_canon.insert(canon, bytes);
    }

    let buckets = allocate_module_buckets(&pairs);
    let buckets_dir = out_dir.join("buckets");
    mkdir_all(&buckets_dir)?;
    for b in &buckets {
        write_bucket_tar(
            &buckets_dir.join(format!("{}.tar", b.id)),
            opt_level,
            &target_triple,
            &b.cgus,
            &bc_by_canon,
        )?;
    }

    let mut native_entries: Vec<(String, Vec<u8>)> = Vec::new();
    collect_dir_entries(&cap_dir.join("native"), "bin", &mut native_entries)?;
    if cap.has_raw_dylibs {
        collect_dir_entries(
            &cap_dir.join("raw-dylibs"),
            "raw-dylibs",
            &mut native_entries,
        )?;
    }
    native_entries.sort_by(|a, b| a.0.cmp(&b.0));
    write_deterministic_tar(&out_dir.join("bucket-native.tar"), &native_entries)?;

    let final_args = rewrite_final_link_args(&cap.args, &buckets);
    let output_name = Path::new(&cap.output_path)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid outputPath {}", cap.output_path))?;

    let mut fl_json = String::new();
    fl_json.push_str("{\"targetTriple\":");
    push_json_str(&mut fl_json, &target_triple);
    fl_json.push_str(",\"outputName\":");
    push_json_str(&mut fl_json, output_name);
    fl_json.push_str(",\"cwd\":");
    push_json_str(&mut fl_json, cwd);
    fl_json.push_str(",\"args\":[");
    for (i, a) in final_args.iter().enumerate() {
        if i > 0 {
            fl_json.push(',');
        }
        push_json_str(&mut fl_json, a);
    }
    fl_json.push_str("]}\n");
    write_file(out_dir.join("bucket-link.json"), fl_json.as_bytes())?;
    write_manifest_json(&out_dir.join("bucket-manifest.json"), false, "", &buckets)?;

    // Clean up raw capture scratch so the overlay snapshot only stores compact bucket tars.
    let _ = fs::remove_dir_all(&cap_dir);
    Ok(())
}

fn write_bucket_tar(
    tar_path: &Path,
    opt_level: &str,
    target_triple: &str,
    cgus: &[String],
    bc_by_canon: &BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    let mut job_json = String::new();
    job_json.push_str("{\"optLevel\":");
    push_json_str(&mut job_json, opt_level);
    job_json.push_str(",\"targetTriple\":");
    push_json_str(&mut job_json, target_triple);
    job_json.push_str(",\"cgus\":[");
    for (i, cgu) in cgus.iter().enumerate() {
        if i > 0 {
            job_json.push(',');
        }
        push_json_str(&mut job_json, cgu);
    }
    job_json.push_str("]}\n");

    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(1 + cgus.len());
    entries.push(("job.json".to_string(), job_json.into_bytes()));
    for cgu in cgus {
        let bytes = bc_by_canon
            .get(cgu)
            .ok_or_else(|| format!("missing bitcode for {cgu}"))?;
        entries.push((format!("bc/{cgu}"), bytes.clone()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    write_deterministic_tar(tar_path, &entries)
}

fn write_manifest_json(
    path: &Path,
    inline: bool,
    rlib_name: &str,
    buckets: &[ModuleBucket],
) -> Result<(), String> {
    let total: usize = buckets.iter().map(|b| b.cgus.len()).sum();
    let mut mf = String::new();
    mf.push_str(&format!(
        "{{\"inline\":{inline},\"totalCgus\":{total},\"rlibName\":"
    ));
    push_json_str(&mut mf, rlib_name);
    mf.push_str(",\"buckets\":[");
    for (i, b) in buckets.iter().enumerate() {
        if i > 0 {
            mf.push(',');
        }
        mf.push_str("{\"id\":");
        push_json_str(&mut mf, &b.id);
        mf.push_str(&format!(",\"cgus\":{}}}", b.cgus.len()));
    }
    mf.push_str("]}\n");
    write_file(path, mf.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BucketJob {
    opt_level: String,
    target_triple: String,
    cgus: Vec<String>,
}

pub fn cmd_bucket_compile(args: &[String]) -> Result<i32, String> {
    if args.len() < 2 {
        eprintln!("usage: unit bucket-compile <bucket-tar> <out-obj>");
        return Ok(2);
    }
    let bucket_tar = Path::new(&args[0]);
    let out_obj = Path::new(&args[1]);

    let work = Path::new("/rb");
    let _ = fs::remove_dir_all(work);
    mkdir_all(work)?;
    extract_tar(bucket_tar, work)?;

    let job_text =
        fs::read_to_string(work.join("job.json")).map_err(|e| format!("read job.json: {e}"))?;
    let job = parse_bucket_job(&job_text)?;
    let rust_lld = find_rust_lld(&job.target_triple)?;

    let mut bc_paths: Vec<PathBuf> = Vec::with_capacity(job.cgus.len());
    for cgu in &job.cgus {
        bc_paths.push(work.join("bc").join(cgu));
    }
    if let Some(parent) = out_obj.parent() {
        mkdir_all(parent)?;
    }
    run_lld_relocatable(&rust_lld, &job.opt_level, &bc_paths, out_obj)?;
    let _ = fs::remove_dir_all(work);
    Ok(0)
}

fn run_ar_pack(cwd: &Path, out_rlib: &Path, members: &[String]) -> Result<(), String> {
    let status = Command::new("ar")
        .arg("rcsD")
        .arg(out_rlib)
        .args(members)
        .current_dir(cwd)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("spawn ar rcsD: {e}"))?;
    if !status.success() {
        return Err(format!("ar rcsD failed with {status}"));
    }
    Ok(())
}

pub fn cmd_bucket_pack(args: &[String]) -> Result<i32, String> {
    if args.len() < 4 {
        eprintln!("usage: unit bucket-pack <meta-tar> <objs-dir> <rlib-name> <out-dir>");
        return Ok(2);
    }
    let meta_tar = Path::new(&args[0]);
    let objs_dir = Path::new(&args[1]);
    let rlib_name = &args[2];
    let out_dir = Path::new(&args[3]);

    let work = Path::new("/rb");
    let _ = fs::remove_dir_all(work);
    mkdir_all(work.join("ar"))?;
    mkdir_all(work.join("top"))?;
    extract_tar(meta_tar, work)?;

    mkdir_all(out_dir)?;

    if let Ok(entries) = fs::read_dir(work.join("top")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(name) = p.file_name() {
                    fs::copy(&p, out_dir.join(name))
                        .map_err(|e| format!("copy top/{}: {e}", name.to_string_lossy()))?;
                }
            }
        }
    }

    let ar_dir = work.join("ar");
    let mut existing: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&ar_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    existing.push(name.to_string());
                }
            }
        }
    }
    existing.sort();

    let mut used: BTreeSet<String> = existing.iter().cloned().collect();
    let mut members: Vec<String> = Vec::new();
    for special in ["lib.rmeta", "lib.rmeta-link"] {
        if existing.iter().any(|x| x == special) {
            members.push(special.to_string());
        }
    }
    for name in &existing {
        if name != "lib.rmeta" && name != "lib.rmeta-link" {
            members.push(name.clone());
        }
    }

    let mut bucket_objs: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(objs_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("o") {
                bucket_objs.push(p);
            }
        }
    }
    bucket_objs.sort();
    for obj in bucket_objs {
        let base = obj
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid obj {}", obj.display()))?;
        let name = unique_dest_name(&mut used, base);
        fs::copy(&obj, ar_dir.join(&name))
            .map_err(|e| format!("copy {}: {e}", obj.display()))?;
        members.push(name);
    }

    let out_rlib = out_dir.join(rlib_name);
    let _ = fs::remove_file(&out_rlib);
    run_ar_pack(&ar_dir, &out_rlib, &members)?;
    let _ = fs::remove_dir_all(work);
    Ok(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinalLinkSpec {
    target_triple: String,
    output_name: String,
    cwd: String,
    args: Vec<String>,
}

pub fn cmd_bucket_link(args: &[String]) -> Result<i32, String> {
    if args.len() < 5 {
        eprintln!(
            "usage: unit bucket-link <final-link-json> <native-tar> <objs-dir> <reads-file|-> <out-dir>"
        );
        return Ok(2);
    }
    let final_json_path = Path::new(&args[0]);
    let native_tar_path = Path::new(&args[1]);
    let objs_dir = Path::new(&args[2]);
    let reads_file = &args[3];
    let out_dir = Path::new(&args[4]);

    unpack_view_tar()?;
    if reads_file != "-" {
        install_reads_symlinks_path(Path::new(reads_file))?;
    }

    let work = Path::new("/rb");
    let _ = fs::remove_dir_all(work);
    mkdir_all(work.join("native"))?;
    extract_tar(native_tar_path, &work.join("native"))?;

    let buckets_link = work.join("buckets");
    let _ = fs::remove_file(&buckets_link);
    std::os::unix::fs::symlink(objs_dir, &buckets_link)
        .map_err(|e| format!("symlink /rb/buckets -> {}: {e}", objs_dir.display()))?;

    let fl_text = fs::read_to_string(final_json_path)
        .map_err(|e| format!("read {}: {e}", final_json_path.display()))?;
    let spec = parse_final_link_json(&fl_text)?;

    mkdir_all(out_dir)?;
    let out_bin = out_dir.join(&spec.output_name);
    let rust_lld = find_rust_lld(&spec.target_triple)?;

    let mut cmd = Command::new(&rust_lld);
    cmd.arg("-flavor")
        .arg("gnu")
        .args(&spec.args)
        .arg("-o")
        .arg(&out_bin)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if !spec.cwd.is_empty() && Path::new(&spec.cwd).is_dir() {
        cmd.current_dir(&spec.cwd);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("spawn {}: {e}", rust_lld.display()))?;
    if !status.success() {
        return Err(format!("rust-lld final link failed with {status}"));
    }
    let _ = fs::remove_dir_all(work);
    Ok(0)
}

fn sanitize_member_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("member.o");
    if base.is_empty() || base == "." || base == ".." {
        "member.o".to_string()
    } else {
        base.to_string()
    }
}

pub fn extract_all_rlib_members(path: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_ar_archive_all(&data).map_err(|e| format!("parse ar {}: {e}", path.display()))
}

pub fn parse_ar_archive_all(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if data.len() < 8 || &data[..8] != b"!<arch>\n" {
        return Err("invalid ar magic".to_string());
    }
    let mut pos = 8usize;
    let mut gnu_names: &[u8] = &[];
    let mut out = Vec::new();
    while pos + 60 <= data.len() {
        let hdr = &data[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            return Err(format!("corrupt ar member header at byte {pos}"));
        }
        let size_str = std::str::from_utf8(&hdr[48..58])
            .map_err(|_| "non-utf8 ar size")?
            .trim();
        let size: usize = size_str
            .parse()
            .map_err(|e| format!("invalid ar size {size_str:?}: {e}"))?;
        let body_start = pos + 60;
        let body_end = body_start
            .checked_add(size)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| "ar member extends past EOF".to_string())?;
        let raw_name = std::str::from_utf8(&hdr[0..16])
            .map_err(|_| "non-utf8 ar name")?
            .trim_end_matches(' ');
        let mut body = &data[body_start..body_end];

        let resolved: String;
        if raw_name == "//" {
            gnu_names = body;
            pos = body_end + (size & 1);
            continue;
        } else if raw_name == "/" || raw_name == "/SYM64/" {
            pos = body_end + (size & 1);
            continue;
        } else if let Some(off_str) = raw_name.strip_prefix('/') {
            let off: usize = off_str
                .trim_end_matches('/')
                .parse()
                .map_err(|e| format!("invalid GNU ar offset {raw_name:?}: {e}"))?;
            if off >= gnu_names.len() {
                return Err(format!("GNU ar name offset {off} out of range"));
            }
            let slice = &gnu_names[off..];
            let end = slice
                .iter()
                .position(|&b| b == b'\n' || b == 0)
                .unwrap_or(slice.len());
            let s = std::str::from_utf8(&slice[..end]).map_err(|_| "non-utf8 GNU ar name")?;
            resolved = s.trim_end_matches('/').to_string();
        } else if let Some(len_str) = raw_name.strip_prefix("#1/") {
            let nlen: usize = len_str
                .parse()
                .map_err(|e| format!("invalid BSD ar name len {raw_name:?}: {e}"))?;
            if nlen > body.len() {
                return Err("BSD ar extended name exceeds member size".to_string());
            }
            let s = std::str::from_utf8(&body[..nlen]).map_err(|_| "non-utf8 BSD ar name")?;
            resolved = s.trim_end_matches('\0').to_string();
            body = &body[nlen..];
        } else {
            resolved = raw_name.trim_end_matches('/').to_string();
        }

        if !resolved.is_empty() && !resolved.starts_with("__.SYMDEF") {
            out.push((resolved, body.to_vec()));
        }
        pos = body_end + (size & 1);
    }
    Ok(out)
}

fn collect_dir_entries(
    root: &Path,
    prefix: &str,
    out: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(());
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("non-utf8 path {}", p.display()))?;
        let rel = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if p.is_dir() {
            collect_dir_entries(&p, &rel, out)?;
        } else if p.is_file() {
            let bytes = fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
            out.push((rel, bytes));
        }
    }
    Ok(())
}

pub fn write_deterministic_tar(path: &Path, entries: &[(String, Vec<u8>)]) -> Result<(), String> {
    let mut file =
        fs::File::create(path).map_err(|e| format!("create tar {}: {e}", path.display()))?;
    for (name, data) in entries {
        if name.len() > 100 {
            let mut long_bytes = name.as_bytes().to_vec();
            long_bytes.push(0);
            write_tar_header(&mut file, "././@LongLink", long_bytes.len() as u64, b'L')?;
            write_tar_payload(&mut file, &long_bytes)?;
        }
        let short = &name.as_bytes()[..name.len().min(100)];
        let short_str = std::str::from_utf8(short).unwrap_or("file");
        write_tar_header(&mut file, short_str, data.len() as u64, b'0')?;
        write_tar_payload(&mut file, data)?;
    }
    let zeros = [0u8; 1024];
    file.write_all(&zeros)
        .map_err(|e| format!("finalize tar {}: {e}", path.display()))?;
    Ok(())
}

fn write_tar_header(w: &mut impl Write, name: &str, size: u64, typeflag: u8) -> Result<(), String> {
    let mut hdr = [0u8; 512];
    let nb = name.as_bytes();
    hdr[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let cksum_oct = format!("{cksum:06o}\0 ");
    hdr[148..156].copy_from_slice(cksum_oct.as_bytes());
    w.write_all(&hdr)
        .map_err(|e| format!("write tar header: {e}"))
}

fn write_tar_payload(w: &mut impl Write, data: &[u8]) -> Result<(), String> {
    w.write_all(data)
        .map_err(|e| format!("write tar payload: {e}"))?;
    let rem = data.len() % 512;
    if rem != 0 {
        let pad = [0u8; 512];
        w.write_all(&pad[..512 - rem])
            .map_err(|e| format!("write tar pad: {e}"))?;
    }
    Ok(())
}

fn is_safe_relative_path(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| !matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
}

pub fn extract_tar(tar_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let data = fs::read(tar_path).map_err(|e| format!("read tar {}: {e}", tar_path.display()))?;
    let mut pos = 0usize;
    let mut next_long_name: Option<String> = None;
    while pos + 512 <= data.len() {
        let hdr = &data[pos..pos + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let size_raw = std::str::from_utf8(&hdr[124..136])
            .map_err(|_| "non-utf8 tar size")?
            .trim_matches(|c: char| c == '\0' || c == ' ');
        let size = if size_raw.is_empty() {
            0usize
        } else {
            usize::from_str_radix(size_raw, 8)
                .map_err(|e| format!("invalid octal tar size {size_raw:?}: {e}"))?
        };
        let typeflag = hdr[156];
        let body_start = pos + 512;
        let body_end = body_start
            .checked_add(size)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| "tar entry extends past EOF".to_string())?;
        let blocks = size.div_ceil(512);
        let next_pos = body_start + blocks * 512;

        if typeflag == b'L' {
            let s = std::str::from_utf8(&data[body_start..body_end])
                .map_err(|_| "non-utf8 GNU LongLink")?;
            next_long_name = Some(s.trim_end_matches('\0').to_string());
            pos = next_pos;
            continue;
        }

        let name = if let Some(long) = next_long_name.take() {
            long
        } else {
            let raw = std::str::from_utf8(&hdr[..100])
                .map_err(|_| "non-utf8 tar name")?
                .trim_end_matches('\0');
            let prefix = std::str::from_utf8(&hdr[345..500])
                .map_err(|_| "non-utf8 tar prefix")?
                .trim_end_matches('\0');
            if prefix.is_empty() {
                raw.to_string()
            } else {
                format!("{prefix}/{raw}")
            }
        };

        if typeflag == b'0' || typeflag == 0 {
            let clean = name.trim_start_matches("./").trim_start_matches('/');
            if is_safe_relative_path(clean) {
                let target = dest_dir.join(clean);
                if let Some(parent) = target.parent() {
                    mkdir_all(parent)?;
                }
                write_file(&target, &data[body_start..body_end])?;
            }
        }
        pos = next_pos;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureSpec {
    output_path: String,
    opt_level: String,
    has_raw_dylibs: bool,
    args: Vec<String>,
}

fn parse_capture_json(text: &str) -> Result<CaptureSpec, String> {
    let mut p = Parser::new(text);
    p.skip_ws();
    if p.peek() != Some(b'{') {
        return Err("capture.json: expected JSON object".to_string());
    }
    let mut spec = CaptureSpec {
        output_path: String::new(),
        opt_level: String::new(),
        has_raw_dylibs: false,
        args: Vec::new(),
    };
    p.for_each_object_entry(|p, key| {
        match key {
            "outputPath" => spec.output_path = p.parse_opt_string()?.unwrap_or_default(),
            "optLevel" => spec.opt_level = p.parse_opt_string()?.unwrap_or_default(),
            "hasRawDylibs" => spec.has_raw_dylibs = p.parse_bool()?,
            "args" => {
                p.skip_ws();
                if p.peek() == Some(b'[') {
                    spec.args = p.parse_string_array()?;
                } else {
                    p.skip_value()?;
                }
            }
            _ => p.skip_value()?,
        }
        Ok(())
    })?;
    p.finish()?;
    Ok(spec)
}

fn parse_bucket_job(text: &str) -> Result<BucketJob, String> {
    let mut p = Parser::new(text);
    p.skip_ws();
    if p.peek() != Some(b'{') {
        return Err("job.json: expected JSON object".to_string());
    }
    let mut job = BucketJob {
        opt_level: "3".to_string(),
        target_triple: String::new(),
        cgus: Vec::new(),
    };
    p.for_each_object_entry(|p, key| {
        match key {
            "optLevel" => job.opt_level = p.parse_opt_string()?.unwrap_or_else(|| "3".to_string()),
            "targetTriple" => job.target_triple = p.parse_opt_string()?.unwrap_or_default(),
            "cgus" => {
                p.skip_ws();
                if p.peek() == Some(b'[') {
                    job.cgus = p.parse_string_array()?;
                } else {
                    p.skip_value()?;
                }
            }
            _ => p.skip_value()?,
        }
        Ok(())
    })?;
    p.finish()?;
    Ok(job)
}

fn parse_final_link_json(text: &str) -> Result<FinalLinkSpec, String> {
    let mut p = Parser::new(text);
    p.skip_ws();
    if p.peek() != Some(b'{') {
        return Err("bucket-link.json: expected JSON object".to_string());
    }
    let mut spec = FinalLinkSpec {
        target_triple: String::new(),
        output_name: String::new(),
        cwd: String::new(),
        args: Vec::new(),
    };
    p.for_each_object_entry(|p, key| {
        match key {
            "targetTriple" => spec.target_triple = p.parse_opt_string()?.unwrap_or_default(),
            "outputName" => spec.output_name = p.parse_opt_string()?.unwrap_or_default(),
            "cwd" => spec.cwd = p.parse_opt_string()?.unwrap_or_default(),
            "args" => {
                p.skip_ws();
                if p.peek() == Some(b'[') {
                    spec.args = p.parse_string_array()?;
                } else {
                    p.skip_value()?;
                }
            }
            _ => p.skip_value()?,
        }
        Ok(())
    })?;
    p.finish()?;
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_dominant_module_handles_v0_and_legacy_mangling() {
        let v0_bc = b"BC\xc0\xde..._RNvNtCshk2569YGFJZ_2rg5flags5parse2go_RNvNtCshk2569YGFJZ_2rg5flags4defs3all_RNvNtCshk2569YGFJZ_2rg6logger4init";
        assert_eq!(extract_dominant_module(v0_bc, "rg"), "flags");

        let legacy_bc = b"BC\xc0\xde..._ZN12grep_printer8standard8Standard5write17h1234567890abcdefE";
        assert_eq!(extract_dominant_module(legacy_bc, "grep_printer"), "standard");

        let generic_bc = b"BC\xc0\xde..._RNvNtCs123456_4core3ptr13drop_in_place";
        assert_eq!(extract_dominant_module(generic_bc, "rg"), "_shared_generic");
    }

    #[test]
    fn canonical_cgu_name_strips_session_tokens_and_normalizes_fallbacks() {
        let mut u1 = BTreeSet::new();
        let mut s1 = 0;
        let mut u2 = BTreeSet::new();
        let mut s2 = 0;
        let a = canonical_cgu_name("rg.0i5mr4uaby77k7lcmwlih1ygh.1pk1i0h.rcgu.o", &mut s1, &mut u1);
        let b = canonical_cgu_name("rg.0i5mr4uaby77k7lcmwlih1ygh.0yizytr.rcgu.o", &mut s2, &mut u2);
        assert_eq!(a, "m.0i5mr4uaby77k7lcmwlih1ygh.o");
        assert_eq!(a, b);
        assert_eq!(
            canonical_cgu_name("rg.rg.6b415a2d715295e3-cgu.04.rcgu.o", &mut s1, &mut u1),
            "cgu.004.o"
        );
    }

    #[test]
    fn allocate_module_buckets_caps_large_groups_and_isolates_plus_one_cgu() {
        let mut items = Vec::new();
        for i in 0..95 {
            items.push((format!("m.{i:025}.o"), "_shared_generic".to_string()));
        }
        for i in 0..12 {
            items.push((format!("m.{:025}.o", 1000 + i), "flags".to_string()));
        }
        for i in 0..8 {
            items.push((format!("m.{:025}.o", 2000 + i), "search".to_string()));
        }

        let b1 = allocate_module_buckets(&items);
        assert_eq!(b1.len(), 10);
        for b in &b1 {
            assert!(
                b.cgus.len() <= 24,
                "bucket {} unexpectedly large: {} cgus",
                b.id,
                b.cgus.len()
            );
        }

        let mut items2 = items.clone();
        items2.push(("m.9999999999999999999999999.o".to_string(), "flags".to_string()));
        let b2 = allocate_module_buckets(&items2);
        let m1: BTreeMap<_, _> = b1.iter().map(|b| (b.id.clone(), b.cgus.clone())).collect();
        let m2: BTreeMap<_, _> = b2.iter().map(|b| (b.id.clone(), b.cgus.clone())).collect();
        let changed: Vec<_> = m2
            .iter()
            .filter(|(k, v)| m1.get(*k) != Some(*v))
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(changed, vec!["flags-00".to_string()]);
    }

    #[test]
    fn deduplicate_native_members_preserves_duplicate_basenames_and_reserved_names() {
        let native = vec![
            ("a/util.o".to_string(), b"obj1".to_vec()),
            ("b/util.o".to_string(), b"obj2".to_vec()),
            ("bucket_00.o".to_string(), b"native_bucket".to_vec()),
        ];
        let mut reserved = BTreeSet::new();
        reserved.insert("lib.rmeta".to_string());
        reserved.insert("bucket_00.o".to_string());

        let deduped = deduplicate_native_members(&native, &reserved);
        let names: Vec<&str> = deduped.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["util.o", "001_util.o", "001_bucket_00.o"]);
        assert_eq!(deduped[0].1, b"obj1");
        assert_eq!(deduped[1].1, b"obj2");
        assert_eq!(deduped[2].1, b"native_bucket");
    }

    #[test]
    fn capture_ld_handles_attached_script_flag_and_rewrites_final_link() {
        let dir = env::temp_dir().join(format!("rb-capture-script-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bc_dir = dir.join("bc");
        let native_dir = dir.join("native");
        let raw_dir = dir.join("raw-dylibs");
        mkdir_all(&bc_dir).unwrap();
        mkdir_all(&native_dir).unwrap();

        let script = dir.join("link.x");
        write_file(&script, b"SECTIONS {}").unwrap();
        let out_bin = dir.join("app");
        let args = vec![
            format!("-T{}", script.display()),
            "-o".to_string(),
            out_bin.to_string_lossy().to_string(),
        ];

        let cap = capture_ld_args(&args, "", &bc_dir, &native_dir, &raw_dir).unwrap();
        assert_eq!(cap.args, vec!["-T@NATIVE/link.x"]);
        assert_eq!(fs::read(native_dir.join("link.x")).unwrap(), b"SECTIONS {}");

        let buckets = vec![ModuleBucket {
            id: "main-00".to_string(),
            cgus: vec!["m.abc.o".to_string()],
        }];
        let rewritten = rewrite_final_link_args(&cap.args, &buckets);
        assert_eq!(
            rewritten,
            vec!["-T/rb/native/bin/link.x", "/rb/buckets/main-00.o"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deterministic_tar_roundtrips_long_paths_double_dots_and_rejects_traversal() {
        let dir = env::temp_dir().join(format!("rb-tar-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tar_path = dir.join("b.tar");
        let long_path = format!("bc/{}/m.0i5mr4uaby77k7lcmwlih1ygh.o", "mod_".repeat(30));
        let entries = vec![
            ("job.json".to_string(), b"{\"optLevel\":\"3\"}\n".to_vec()),
            ("bc/foo..bar.o".to_string(), b"double-dot-ok".to_vec()),
            ("../escape.o".to_string(), b"must-not-escape".to_vec()),
            (long_path.clone(), b"BC\xc0\xde\x01\x02".to_vec()),
        ];
        write_deterministic_tar(&tar_path, &entries).unwrap();
        let out_dir = dir.join("out");
        fs::create_dir_all(&out_dir).unwrap();
        extract_tar(&tar_path, &out_dir).unwrap();
        assert_eq!(
            fs::read(out_dir.join(&long_path)).unwrap(),
            b"BC\xc0\xde\x01\x02"
        );
        assert_eq!(
            fs::read(out_dir.join("bc/foo..bar.o")).unwrap(),
            b"double-dot-ok"
        );
        assert!(!dir.join("escape.o").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_parsers_roundtrip_specs_including_cwd() {
        let cap = parse_capture_json(
            r#"{"outputPath":"/t/app","optLevel":"3","hasRawDylibs":true,"args":["-L/x","@BC/a.o"]}"#,
        )
        .unwrap();
        assert_eq!(cap.output_path, "/t/app");
        assert_eq!(cap.opt_level, "3");
        assert!(cap.has_raw_dylibs);
        assert_eq!(cap.args, vec!["-L/x", "@BC/a.o"]);

        let job = parse_bucket_job(
            r#"{"optLevel":"2","targetTriple":"x86_64-unknown-linux-gnu","cgus":["m.1.o"]}"#,
        )
        .unwrap();
        assert_eq!(job.opt_level, "2");
        assert_eq!(job.target_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(job.cgus, vec!["m.1.o"]);

        let fl = parse_final_link_json(
            r#"{"targetTriple":"x86_64-unknown-linux-gnu","outputName":"rg","cwd":"/src","args":["-lssl"]}"#,
        )
        .unwrap();
        assert_eq!(fl.target_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(fl.output_name, "rg");
        assert_eq!(fl.cwd, "/src");
        assert_eq!(fl.args, vec!["-lssl"]);
    }

    #[test]
    fn resolve_thinlto_jobs_defaults_to_two() {
        assert_eq!(resolve_thinlto_jobs(None), 2);
        assert_eq!(resolve_thinlto_jobs(Some("1")), 1);
        assert_eq!(resolve_thinlto_jobs(Some("0")), 2);
        assert_eq!(resolve_thinlto_jobs(Some("bad")), 2);
    }
}
