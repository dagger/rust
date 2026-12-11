//! Standalone `fastc-linker` wrapper compiled once per Dagger toolchain image
//! (zero external crate dependencies — pure-Rust BLAKE3 + `std` only).
//!
//! Invokes the container's bundled sysroot `rust-lld` (directly or via
//! `cc -B<gcc-ld> -fuse-ld=lld`) with a BLAKE3-namespaced, size-bounded ThinLTO
//! cache under `FASTC_CACHE_DIR` (mounted via `withVolatileDirectory("/inc/lto")`),
//! ignoring ephemeral temp-path flags (`--version-script=`, `--dynamic-list=`,
//! `-Map=`, `-o`, `-L`, `-l`, `-B`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const DEFAULT_CACHE_POLICY: &str = "cache_size_bytes=4g:prune_interval=1h";

// --- Minimal spec-compliant pure-Rust BLAKE3 (single-hash, arbitrary length) ---

const IV: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
    0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];

const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;

const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

#[inline]
fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

fn round(state: &mut [u32; 16], m: &[u32; 16]) {
    g(state, 0, 4, 8, 12, m[0], m[1]);
    g(state, 1, 5, 9, 13, m[2], m[3]);
    g(state, 2, 6, 10, 14, m[4], m[5]);
    g(state, 3, 7, 11, 15, m[6], m[7]);
    g(state, 0, 5, 10, 15, m[8], m[9]);
    g(state, 1, 6, 11, 12, m[10], m[11]);
    g(state, 2, 7, 8, 13, m[12], m[13]);
    g(state, 3, 4, 9, 14, m[14], m[15]);
}

fn permute(m: &mut [u32; 16]) {
    let mut permuted = [0u32; 16];
    for i in 0..16 {
        permuted[i] = m[MSG_PERMUTATION[i]];
    }
    *m = permuted;
}

fn compress(
    cv: &[u32; 8],
    block_words: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut state = [
        cv[0], cv[1], cv[2], cv[3], cv[4], cv[5], cv[6], cv[7],
        IV[0], IV[1], IV[2], IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut block = *block_words;
    for r in 0..7 {
        round(&mut state, &block);
        if r < 6 {
            permute(&mut block);
        }
    }
    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= cv[i];
    }
    state
}

fn first_8_words(out: [u32; 16]) -> [u32; 8] {
    [out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7]]
}

fn words_from_le_bytes(bytes: &[u8]) -> [u32; 16] {
    let mut words = [0u32; 16];
    for (i, chunk) in bytes.chunks_exact(4).take(16).enumerate() {
        words[i] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    words
}

struct Output {
    input_cv: [u32; 8],
    block_words: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Output {
    fn chaining_value(&self) -> [u32; 8] {
        first_8_words(compress(
            &self.input_cv,
            &self.block_words,
            self.counter,
            self.block_len,
            self.flags,
        ))
    }

    fn root_hash(&self) -> [u8; 32] {
        let words = compress(
            &self.input_cv,
            &self.block_words,
            0,
            self.block_len,
            self.flags | ROOT,
        );
        let mut out = [0u8; 32];
        for (i, w) in words.iter().take(8).enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

struct ChunkState {
    cv: [u32; 8],
    chunk_counter: u64,
    block: [u8; BLOCK_LEN],
    block_len: u8,
    blocks_compressed: u8,
}

impl ChunkState {
    fn new(chunk_counter: u64) -> Self {
        Self {
            cv: IV,
            chunk_counter,
            block: [0u8; BLOCK_LEN],
            block_len: 0,
            blocks_compressed: 0,
        }
    }

    fn len(&self) -> usize {
        BLOCK_LEN * (self.blocks_compressed as usize) + (self.block_len as usize)
    }

    fn start_flag(&self) -> u32 {
        if self.blocks_compressed == 0 {
            CHUNK_START
        } else {
            0
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if (self.block_len as usize) == BLOCK_LEN {
                let words = words_from_le_bytes(&self.block);
                self.cv = first_8_words(compress(
                    &self.cv,
                    &words,
                    self.chunk_counter,
                    BLOCK_LEN as u32,
                    self.start_flag(),
                ));
                self.blocks_compressed += 1;
                self.block = [0u8; BLOCK_LEN];
                self.block_len = 0;
            }
            let want = BLOCK_LEN - (self.block_len as usize);
            let take = want.min(input.len());
            self.block[self.block_len as usize..self.block_len as usize + take]
                .copy_from_slice(&input[..take]);
            self.block_len += take as u8;
            input = &input[take..];
        }
    }

    fn output(&self) -> Output {
        Output {
            input_cv: self.cv,
            block_words: words_from_le_bytes(&self.block),
            counter: self.chunk_counter,
            block_len: self.block_len as u32,
            flags: self.start_flag() | CHUNK_END,
        }
    }
}

fn parent_output(left: [u32; 8], right: [u32; 8]) -> Output {
    let mut block_words = [0u32; 16];
    block_words[..8].copy_from_slice(&left);
    block_words[8..].copy_from_slice(&right);
    Output {
        input_cv: IV,
        block_words,
        counter: 0,
        block_len: BLOCK_LEN as u32,
        flags: PARENT,
    }
}

struct Blake3Hasher {
    chunk_state: ChunkState,
    cv_stack: [[u32; 8]; 54],
    cv_stack_len: usize,
}

impl Blake3Hasher {
    fn new() -> Self {
        Self {
            chunk_state: ChunkState::new(0),
            cv_stack: [[0u32; 8]; 54],
            cv_stack_len: 0,
        }
    }

    fn add_chunk_cv(&mut self, mut new_cv: [u32; 8], mut total_chunks: u64) {
        while total_chunks & 1 == 0 {
            self.cv_stack_len -= 1;
            let left = self.cv_stack[self.cv_stack_len];
            new_cv = parent_output(left, new_cv).chaining_value();
            total_chunks >>= 1;
        }
        self.cv_stack[self.cv_stack_len] = new_cv;
        self.cv_stack_len += 1;
    }

    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.chunk_state.len() == CHUNK_LEN {
                let chunk_cv = self.chunk_state.output().chaining_value();
                let total_chunks = self.chunk_state.chunk_counter + 1;
                self.add_chunk_cv(chunk_cv, total_chunks);
                self.chunk_state = ChunkState::new(total_chunks);
            }
            let want = CHUNK_LEN - self.chunk_state.len();
            let take = want.min(input.len());
            self.chunk_state.update(&input[..take]);
            input = &input[take..];
        }
    }

    fn finalize_hex(&self) -> String {
        let mut output = self.chunk_state.output();
        let mut parent_nodes_remaining = self.cv_stack_len;
        while parent_nodes_remaining > 0 {
            parent_nodes_remaining -= 1;
            output = parent_output(
                self.cv_stack[parent_nodes_remaining],
                output.chaining_value(),
            );
        }
        let hash = output.root_hash();
        let mut hex = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for b in hash {
            hex.push(HEX[(b >> 4) as usize] as char);
            hex.push(HEX[(b & 0xf) as usize] as char);
        }
        hex
    }
}

// --- Linker wrapper logic (mirrors crates/fastc/crates/fastc-linker) ---

struct LinkerEnv {
    real_linker: String,
    rust_lld: Option<PathBuf>,
    opt_level: String,
    rustc_commit: String,
    llvm_version: String,
    target: String,
    cache_dir: PathBuf,
}

impl LinkerEnv {
    fn from_env() -> Self {
        let target = env::var("FASTC_TARGET")
            .or_else(|_| env::var("FASTC_HOST_TRIPLE"))
            .unwrap_or_else(|_| "x86_64-unknown-linux-gnu".to_string());
        let default_linker = if target.contains("windows") {
            "lld-link".to_string()
        } else {
            "cc".to_string()
        };
        let real_linker = env::var("FASTC_REAL_LINKER")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or(default_linker);
        let rust_lld = env::var_os("FASTC_RUST_LLD")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let opt_level = env::var("FASTC_OPT_LEVEL")
            .ok()
            .filter(|s| s == "2" || s == "3")
            .unwrap_or_else(|| "3".to_string());
        let rustc_commit = env::var("FASTC_RUSTC_COMMIT").unwrap_or_else(|_| "unknown".to_string());
        let llvm_version = env::var("FASTC_LLVM_VERSION").unwrap_or_default();
        let cache_dir = env::var_os("FASTC_CACHE_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/inc/lto"));
        Self {
            real_linker,
            rust_lld,
            opt_level,
            rustc_commit,
            llvm_version,
            target,
            cache_dir,
        }
    }
}

fn parse_response_file(contents: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in contents.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn expand_response_files(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if let Some(rsp_path) = arg.strip_prefix('@') {
            if let Ok(contents) = fs::read_to_string(rsp_path) {
                out.extend(parse_response_file(&contents));
                continue;
            }
        }
        out.push(arg.clone());
    }
    out
}

fn extract_namespace_flags(raw_args: &[String]) -> Vec<String> {
    let expanded = expand_response_files(raw_args);
    let mut flags = Vec::new();
    let mut i = 0;

    while i < expanded.len() {
        let arg = &expanded[i];

        if arg == "-o" || arg == "-L" || arg == "-l" || arg == "-B" {
            i += 2;
            continue;
        }
        if arg.starts_with("-o")
            || arg.starts_with("-L")
            || arg.starts_with("-l")
            || arg.starts_with("-B")
        {
            i += 1;
            continue;
        }

        if let Some(wl) = arg.strip_prefix("-Wl,") {
            let parts: Vec<&str> = wl.split(',').collect();
            let mut j = 0;
            while j < parts.len() {
                let p = parts[j];
                if p.is_empty()
                    || p.starts_with("--thinlto-cache-dir=")
                    || p.starts_with("--thinlto-cache-policy=")
                    || p == "-cache_path_lto"
                {
                    if p == "-cache_path_lto" && j + 1 < parts.len() {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                if p == "-o"
                    || p == "--version-script"
                    || p == "--dynamic-list"
                    || p == "-Map"
                    || p == "--Map"
                {
                    j += 2;
                    continue;
                }
                if p.starts_with("--version-script=")
                    || p.starts_with("--dynamic-list=")
                    || p.starts_with("-Map=")
                    || p.starts_with("--Map=")
                {
                    j += 1;
                    continue;
                }
                if p == "-mllvm" || p == "-z" || p == "-m" || p == "-plugin-opt" || p == "--plugin-opt" {
                    if j + 1 < parts.len() {
                        flags.push(format!("wl:{p}={}", parts[j + 1]));
                        j += 2;
                        continue;
                    }
                }
                if p.starts_with('-') || p.contains('=') {
                    flags.push(format!("wl:{p}"));
                }
                j += 1;
            }
            i += 1;
            continue;
        }

        if matches!(
            arg.as_str(),
            "-mllvm" | "-z" | "-m" | "-plugin-opt" | "--plugin-opt" | "-Xlinker"
        ) {
            if i + 1 < expanded.len() {
                let next = &expanded[i + 1];
                if !next.starts_with("--thinlto-cache-dir=")
                    && !next.starts_with("--thinlto-cache-policy=")
                {
                    flags.push(format!("{arg}={next}"));
                }
                i += 2;
                continue;
            }
        }

        if matches!(
            arg.as_str(),
            "--version-script" | "--dynamic-list" | "-Map" | "--Map"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with("--version-script=")
            || arg.starts_with("--dynamic-list=")
            || arg.starts_with("-Map=")
            || arg.starts_with("--Map=")
            || arg.starts_with("--thinlto-cache-dir=")
            || arg.starts_with("--thinlto-cache-policy=")
            || arg.starts_with("/lldltocache:")
            || arg.starts_with("/lldltocachepolicy:")
        {
            i += 1;
            continue;
        }

        if arg.starts_with('-') {
            flags.push(arg.clone());
        } else if arg.starts_with('/') && !Path::new(arg).exists() && !arg.contains('.') {
            flags.push(arg.clone());
        }
        i += 1;
    }

    flags.sort();
    flags.dedup();
    flags
}

fn compute_thinlto_namespace(env: &LinkerEnv, raw_args: &[String]) -> String {
    let flags = extract_namespace_flags(raw_args);
    let mut hasher = Blake3Hasher::new();
    hasher.update(b"fastc-thinlto-ns-v1\0");
    hasher.update(env.rustc_commit.as_bytes());
    hasher.update(b"\0");
    hasher.update(env.llvm_version.as_bytes());
    hasher.update(b"\0");
    hasher.update(env.target.as_bytes());
    hasher.update(b"\0");
    hasher.update(env.opt_level.as_bytes());
    hasher.update(b"\0");
    for flag in &flags {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    let hex = hasher.finalize_hex();
    hex[..32].to_string()
}

fn is_direct_lld_driver(real_linker: &str, expanded_args: &[String]) -> bool {
    let base = Path::new(real_linker)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(real_linker);
    if base.contains("lld") || base == "ld" || base == "link.exe" {
        return true;
    }
    expanded_args
        .iter()
        .any(|a| a == "--eh-frame-hdr" || a == "-flavor")
}

fn resolve_gcc_ld_dir(rust_lld: &Path) -> Option<PathBuf> {
    if let Some(parent) = rust_lld.parent() {
        let gcc_ld = parent.join("gcc-ld");
        if gcc_ld.join("ld.lld").is_file() {
            return Some(gcc_ld);
        }
    }
    #[cfg(unix)]
    {
        let mut hasher = Blake3Hasher::new();
        hasher.update(rust_lld.to_string_lossy().as_bytes());
        let key = hasher.finalize_hex();
        let shim_dir = env::temp_dir().join("fastc-ld-shim").join(&key[..16]);
        let link_path = shim_dir.join("ld.lld");
        if link_path.exists() {
            return Some(shim_dir);
        }
        if fs::create_dir_all(&shim_dir).is_ok() {
            let _ = std::os::unix::fs::symlink(rust_lld, &link_path);
            if link_path.exists() {
                return Some(shim_dir);
            }
        }
    }
    None
}

fn build_linker_args(env: &LinkerEnv, raw_args: &[String], cache_dir: &Path) -> Vec<String> {
    let mut final_args: Vec<String> = Vec::with_capacity(raw_args.len() + 6);
    let expanded_args = expand_response_files(raw_args);
    let direct_lld = is_direct_lld_driver(&env.real_linker, &expanded_args);
    let mut has_fuse_ld_lld = false;
    let mut has_non_lld_in_rsp = false;
    let mut has_gcc_ld_b = false;
    let gcc_ld_dir = env.rust_lld.as_deref().and_then(resolve_gcc_ld_dir);

    for arg in &expanded_args {
        if let Some(ld) = arg.strip_prefix("-fuse-ld=") {
            if ld == "lld" || ld.contains("rust-lld") {
                has_fuse_ld_lld = true;
            } else {
                has_non_lld_in_rsp = true;
            }
        }
        if arg.starts_with("-B") && arg.contains("gcc-ld") {
            has_gcc_ld_b = true;
        }
    }

    for arg in raw_args {
        if arg.starts_with("-Wl,--thinlto-cache-dir=")
            || arg.starts_with("-Wl,--thinlto-cache-policy=")
            || arg.starts_with("--thinlto-cache-dir=")
            || arg.starts_with("--thinlto-cache-policy=")
            || arg.starts_with("/lldltocache:")
            || arg.starts_with("/lldltocachepolicy:")
        {
            continue;
        }
        if let Some(ld) = arg.strip_prefix("-fuse-ld=") {
            if ld != "lld" && !ld.contains("rust-lld") && gcc_ld_dir.is_some() {
                continue;
            }
        }
        final_args.push(arg.clone());
    }

    let need_inject_lld = (!has_fuse_ld_lld || has_non_lld_in_rsp) && gcc_ld_dir.is_some();
    let cache_str = cache_dir.to_string_lossy();
    let opt = if env.opt_level == "2" { "2" } else { "3" };

    if env.target.contains("windows") {
        final_args.push(format!("/lldltocache:{cache_str}"));
        final_args.push(format!("/lldltocachepolicy:{DEFAULT_CACHE_POLICY}"));
        final_args.push(format!("/opt:lldlto={opt}"));
    } else if env.target.contains("apple-darwin") {
        if direct_lld {
            final_args.push("-cache_path_lto".to_string());
            final_args.push(cache_str.into_owned());
            final_args.push(format!("--lto-O{opt}"));
        } else {
            if need_inject_lld {
                if let Some(ref dir) = gcc_ld_dir {
                    if !has_gcc_ld_b {
                        final_args.push(format!("-B{}", dir.display()));
                    }
                    final_args.push("-fuse-ld=lld".to_string());
                }
            }
            final_args.push(format!("-Wl,-cache_path_lto,{cache_str}"));
            final_args.push(format!("-Wl,--lto-O{opt}"));
        }
    } else if direct_lld {
        final_args.push(format!("--thinlto-cache-dir={cache_str}"));
        final_args.push(format!("--thinlto-cache-policy={DEFAULT_CACHE_POLICY}"));
        final_args.push(format!("--lto-O{opt}"));
    } else {
        if need_inject_lld {
            if let Some(ref dir) = gcc_ld_dir {
                if !has_gcc_ld_b {
                    final_args.push(format!("-B{}", dir.display()));
                }
                final_args.push("-fuse-ld=lld".to_string());
            }
        }
        final_args.push(format!("-Wl,--thinlto-cache-dir={cache_str}"));
        final_args.push(format!("-Wl,--thinlto-cache-policy={DEFAULT_CACHE_POLICY}"));
        final_args.push(format!("-Wl,--lto-O{opt}"));
    }

    final_args
}

fn main() {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let env = LinkerEnv::from_env();
    let ns = compute_thinlto_namespace(&env, &raw_args);
    let cache_dir = env.cache_dir.join("thinlto").join(ns);
    let _ = fs::create_dir_all(&cache_dir);
    let final_args = build_linker_args(&env, &raw_args, &cache_dir);

    match Command::new(&env.real_linker).args(&final_args).status() {
        Ok(st) => exit(st.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("[fastc-linker] failed to spawn {:?}: {e}", env.real_linker);
            exit(127);
        }
    }
}
