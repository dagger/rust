pub mod ar;
pub mod store;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub use ar::{parse_ar_bytes, read_ar_archive, write_deterministic_ar, ArMember};
pub use store::{clone_or_copy_file, unique_temp_path, CasStore, MaterializeMethod};

/// Raw LLVM bitcode stream magic (`BC\xc0\xde`).
pub const LLVM_BITCODE_MAGIC: [u8; 4] = [0x42, 0x43, 0xC0, 0xDE];
/// LLVM bitcode wrapper magic (`0x0B17C0DE` little-endian).
pub const LLVM_BITCODE_WRAPPER_MAGIC: [u8; 4] = [0xDE, 0xC0, 0x17, 0x0B];

/// Detects whether a member payload is LLVM bitcode (either raw `BC\xc0\xde`
/// or LLVM bitcode wrapper `0x0B17C0DE`). Native ELF/COFF/Mach-O `.o` files
/// and `.rmeta` return `false` and must be copied verbatim.
pub fn is_llvm_bitcode(data: &[u8]) -> bool {
    data.len() >= 4
        && (data[..4] == LLVM_BITCODE_MAGIC || data[..4] == LLVM_BITCODE_WRAPPER_MAGIC)
}

/// Configuration for Mode A `.rlib` bitcode-to-native repacking.
#[derive(Debug, Clone)]
pub struct ModeAConfig<'a> {
    pub rust_lld: &'a Path,
    pub opt_level: &'a str,
    pub target: &'a str,
    pub rustc_commit: &'a str,
    pub extra_lld_flags: &'a [String],
}

/// Summary statistics returned by [`repack_rlib_mode_a`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeAStats {
    pub total_members: usize,
    pub bitcode_members: usize,
    pub cas_hits: usize,
    pub cas_misses: usize,
    pub native_copied: usize,
}

/// Computes the BLAKE3 CAS key for a single Mode A bitcode CGU member.
pub fn mode_a_cgu_key(cfg: &ModeAConfig<'_>, bitcode: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"fastc-mode-a-cgu-v1\0");
    hasher.update(cfg.rustc_commit.as_bytes());
    hasher.update(b"\0");
    hasher.update(cfg.target.as_bytes());
    hasher.update(b"\0");
    hasher.update(cfg.opt_level.as_bytes());
    hasher.update(b"\0");
    for flag in cfg.extra_lld_flags {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(bitcode);
    hasher.finalize().to_hex().to_string()
}

/// Unpacks `rlib_path`, copies non-bitcode members (`.rmeta`, native C `.o`, etc.)
/// verbatim, retrieves cached native `.o`s for bitcode members from `cas`,
/// compiles cache-missed bitcode members in parallel via bundled
/// `rust-lld -flavor gnu -r --lto-O<2|3> --lto-CGO3 -mllvm -function-sections -mllvm -data-sections`,
/// stores compiled outputs in `cas`, and deterministically repacks `rlib_path`
/// via `ar rcDs` + atomic `rename()`.
pub fn repack_rlib_mode_a(
    rlib_path: &Path,
    cas: &CasStore,
    cfg: &ModeAConfig<'_>,
) -> io::Result<ModeAStats> {
    if cfg.opt_level != "2" && cfg.opt_level != "3" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Mode A requires opt-level 2 or 3, got {:?}", cfg.opt_level),
        ));
    }

    let members = read_ar_archive(rlib_path)?;
    if members.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty .rlib archive",
        ));
    }

    if !members.iter().any(|m| is_llvm_bitcode(&m.data)) {
        return Ok(ModeAStats {
            total_members: members.len(),
            native_copied: members.len(),
            ..Default::default()
        });
    }

    let member_names: Vec<String> = members.iter().map(|m| m.name.clone()).collect();
    ar::validate_member_names(&member_names)?;

    // Staging directory next to the `.rlib` (same filesystem as output for atomic rename).
    let out_parent = rlib_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "rlib has no parent"))?;
    let stage_dir = unique_temp_path(out_parent, "modea-stage");
    fs::create_dir_all(&stage_dir)?;
    let _cleanup = DirCleanup(stage_dir.clone());

    let mut stats = ModeAStats {
        total_members: members.len(),
        ..Default::default()
    };

    struct PendingCompile<'a> {
        name: &'a str,
        key: String,
        bc_bytes: &'a [u8],
    }

    let mut pending: Vec<PendingCompile<'_>> = Vec::new();

    for member in &members {
        let staged_path = stage_dir.join(&member.name);
        if is_llvm_bitcode(&member.data) {
            stats.bitcode_members += 1;
            let key = mode_a_cgu_key(cfg, &member.data);
            if cas.get_to_path(&key, &staged_path)?.is_some() {
                stats.cas_hits += 1;
            } else {
                stats.cas_misses += 1;
                pending.push(PendingCompile {
                    name: &member.name,
                    key,
                    bc_bytes: &member.data,
                });
            }
        } else {
            stats.native_copied += 1;
            fs::write(&staged_path, &member.data)?;
        }
    }

    if !pending.is_empty() {
        let lto_opt_flag = format!("--lto-O{}", cfg.opt_level);
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(pending.len())
            .max(1);
        let next_idx = AtomicUsize::new(0);
        let first_err: Mutex<Option<io::Error>> = Mutex::new(None);

        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| loop {
                    if first_err.lock().map(|g| g.is_some()).unwrap_or(true) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= pending.len() {
                        break;
                    }
                    let job = &pending[idx];
                    let res = compile_bitcode_member(
                        cfg.rust_lld,
                        &lto_opt_flag,
                        cfg.extra_lld_flags,
                        &stage_dir,
                        job.name,
                        job.bc_bytes,
                        cas,
                        &job.key,
                    );
                    if let Err(e) = res {
                        if let Ok(mut guard) = first_err.lock() {
                            if guard.is_none() {
                                *guard = Some(e);
                            }
                        }
                        break;
                    }
                });
            }
        });

        if let Some(err) = first_err.into_inner().ok().flatten() {
            return Err(err);
        }
    }

    write_deterministic_ar(&stage_dir, &member_names, rlib_path)?;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
fn compile_bitcode_member(
    rust_lld: &Path,
    lto_opt_flag: &str,
    extra_lld_flags: &[String],
    stage_dir: &Path,
    member_name: &str,
    bc_bytes: &[u8],
    cas: &CasStore,
    key: &str,
) -> io::Result<()> {
    let bc_input = unique_temp_path(stage_dir, "in-bc");
    let obj_output = stage_dir.join(member_name);
    fs::write(&bc_input, bc_bytes)?;

    let out = Command::new(rust_lld)
        .arg("-flavor")
        .arg("gnu")
        .arg("-r")
        .arg(lto_opt_flag)
        .arg("--lto-CGO3")
        .arg("-mllvm")
        .arg("-function-sections")
        .arg("-mllvm")
        .arg("-data-sections")
        .args(extra_lld_flags)
        .arg("-o")
        .arg(&obj_output)
        .arg(&bc_input)
        .output();

    let _ = fs::remove_file(&bc_input);

    let out = out?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "rust-lld -flavor gnu -r failed on {member_name} (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    cas.put_file(key, &obj_output)?;
    Ok(())
}

struct DirCleanup(PathBuf);

impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn test_bitcode_magic_detection() {
        assert!(is_llvm_bitcode(b"BC\xc0\xde\x35\x14\x00\x00"));
        assert!(is_llvm_bitcode(&[0xDE, 0xC0, 0x17, 0x0B, 0x00, 0x00]));
        assert!(!is_llvm_bitcode(b"\x7fELF\x02\x01\x01\x00"));
        assert!(!is_llvm_bitcode(b"BC\xc0"));
        assert!(!is_llvm_bitcode(b""));
    }

    #[test]
    fn test_cas_isolates_chmod_and_ordwr_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = CasStore::new(tmp.path().join("cas")).unwrap();
        let original = b"immutable-native-object-payload-1234567890";
        let key = blake3::hash(original).to_hex().to_string();

        let obj_path = cas.put_bytes(&key, original).unwrap();
        assert_eq!(fs::read(&obj_path).unwrap(), original);

        // Materialize copy #1 and attack it with chmod(0644) + O_RDWR mutation.
        let mat1 = tmp.path().join("out1.o");
        let method = cas.get_to_path(&key, &mat1).unwrap().expect("CAS hit");
        assert!(matches!(
            method,
            MaterializeMethod::Reflink | MaterializeMethod::Copy
        ));

        fs::set_permissions(&mat1, fs::Permissions::from_mode(0o644)).unwrap();
        {
            let mut f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&mat1)
                .unwrap();
            f.write_all(b"POISONED_BY_SAME_UID_ATTACK").unwrap();
            f.flush().unwrap();
        }

        // CAS object AND a fresh materialization must remain completely uncorrupted!
        assert_eq!(fs::read(&obj_path).unwrap(), original);
        let mat2 = tmp.path().join("out2.o");
        cas.get_to_path(&key, &mat2).unwrap().expect("CAS hit 2");
        assert_eq!(fs::read(&mat2).unwrap(), original);
    }

    #[test]
    fn test_deterministic_ar_roundtrip_with_long_names() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        fs::create_dir_all(&stage).unwrap();

        let long_name = "mycrate.mycrate.8f7ed4a49f7ef90b-cgu.0.rcgu.o".to_string();
        let names = vec![
            "lib.rmeta".to_string(),
            long_name.clone(),
            "native_c_helper.o".to_string(),
        ];
        fs::write(stage.join("lib.rmeta"), b"\x7fELFmeta").unwrap();
        fs::write(stage.join(&long_name), b"BC\xc0\xde12345").unwrap();
        fs::write(stage.join("native_c_helper.o"), b"\x7fELFnative").unwrap();

        let out1 = tmp.path().join("liba1.rlib");
        let out2 = tmp.path().join("liba2.rlib");
        write_deterministic_ar(&stage, &names, &out1).unwrap();
        write_deterministic_ar(&stage, &names, &out2).unwrap();

        // Deterministic packing yields byte-identical archives.
        assert_eq!(fs::read(&out1).unwrap(), fs::read(&out2).unwrap());

        let parsed = read_ar_archive(&out1).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "lib.rmeta");
        assert_eq!(parsed[0].data, b"\x7fELFmeta");
        assert_eq!(parsed[1].name, long_name);
        assert_eq!(parsed[1].data, b"BC\xc0\xde12345");
        assert_eq!(parsed[2].name, "native_c_helper.o");
        assert_eq!(parsed[2].data, b"\x7fELFnative");
    }
}
