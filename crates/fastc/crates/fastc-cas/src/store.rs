use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
const FICLONE: libc::Ioctl = 0x4004_9409 as libc::Ioctl;

/// Tamper-proof BLAKE3 content-addressed store.
///
/// Materializes objects via Linux `FICLONE` CoW reflink with safe `fs::copy`
/// fallback — **never** same-UID hardlinks, so a `chmod + O_RDWR` mutation on
/// any materialized file can never poison the CAS object.
#[derive(Debug, Clone)]
pub struct CasStore {
    root: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializeMethod {
    Reflink,
    Copy,
}

impl CasStore {
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("objects"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Computes the object path `<root>/objects/<2-hex>/<rest>`.
    pub fn object_path(&self, key_hex: &str) -> PathBuf {
        let prefix = if key_hex.len() >= 2 {
            &key_hex[..2]
        } else {
            "00"
        };
        self.root.join("objects").join(prefix).join(key_hex)
    }

    pub fn contains(&self, key_hex: &str) -> bool {
        self.object_path(key_hex).is_file()
    }

    /// Stores raw bytes under `key_hex` atomically with `0o444` permissions.
    pub fn put_bytes(&self, key_hex: &str, data: &[u8]) -> io::Result<PathBuf> {
        let dst = self.object_path(key_hex);
        if dst.is_file() {
            return Ok(dst);
        }
        let parent = dst
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid cas object path"))?;
        fs::create_dir_all(parent)?;

        let tmp = unique_temp_path(parent, key_hex);
        let write_res = (|| -> io::Result<()> {
            fs::write(&tmp, data)?;
            set_readonly_mode(&tmp)?;
            fs::rename(&tmp, &dst)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res?;
        Ok(dst)
    }

    /// Stores an existing file under `key_hex` via safe reflink/copy + atomic rename (`0o444`).
    pub fn put_file(&self, key_hex: &str, src: &Path) -> io::Result<PathBuf> {
        let dst = self.object_path(key_hex);
        if dst.is_file() {
            return Ok(dst);
        }
        let parent = dst
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid cas object path"))?;
        fs::create_dir_all(parent)?;

        let tmp = unique_temp_path(parent, key_hex);
        let res = (|| -> io::Result<()> {
            let _ = clone_or_copy_file(src, &tmp)?;
            set_readonly_mode(&tmp)?;
            fs::rename(&tmp, &dst)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res?;
        Ok(dst)
    }

    /// Materializes a cached object to `dst` using safe `FICLONE` reflink or `fs::copy`
    /// (NEVER hardlinks), atomically replacing `dst`.
    /// Returns `Ok(Some(method))` on hit, `Ok(None)` on miss.
    pub fn get_to_path(&self, key_hex: &str, dst: &Path) -> io::Result<Option<MaterializeMethod>> {
        let obj = self.object_path(key_hex);
        if !obj.is_file() {
            return Ok(None);
        }
        let parent = dst
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "dst has no parent"))?;
        fs::create_dir_all(parent)?;

        let tmp = unique_temp_path(parent, "cas-get");
        let res = (|| -> io::Result<MaterializeMethod> {
            let method = clone_or_copy_file(&obj, &tmp)?;
            set_writable_mode(&tmp)?;
            fs::rename(&tmp, dst)?;
            Ok(method)
        })();
        match res {
            Ok(method) => Ok(Some(method)),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                // Handle rare race where object disappeared concurrently.
                if e.kind() == io::ErrorKind::NotFound && !obj.is_file() {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }
}

/// Copies `src` to a brand-new file at `dst` using `FICLONE` CoW reflink when
/// supported by the filesystem, falling back transparently to `io::copy`.
/// Never creates a hardlink.
pub fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<MaterializeMethod> {
    let mut src_file = File::open(src)?;
    let mut dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: Both descriptors are valid open files; FICLONE takes src_fd by value.
        let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
        if rc == 0 {
            return Ok(MaterializeMethod::Reflink);
        }
    }

    io::copy(&mut src_file, &mut dst_file)?;
    Ok(MaterializeMethod::Copy)
}

pub fn unique_temp_path(dir: &Path, tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_tag: String = tag
        .chars()
        .take(24)
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    dir.join(format!(".{safe_tag}.fastc-tmp.{pid}.{seq}"))
}

#[cfg(unix)]
fn set_readonly_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o444))
}

#[cfg(not(unix))]
fn set_readonly_mode(path: &Path) -> io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_readonly(true);
    fs::set_permissions(path, perms)
}

#[cfg(unix)]
fn set_writable_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn set_writable_mode(path: &Path) -> io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_readonly(false);
    fs::set_permissions(path, perms)
}
