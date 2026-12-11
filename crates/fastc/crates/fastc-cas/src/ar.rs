use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use crate::store::unique_temp_path;

const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const HEADER_LEN: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArMember {
    pub name: String,
    pub data: Vec<u8>,
}

/// Reads a GNU or BSD `ar` archive (such as a Rust `.rlib`), handling GNU `/`
/// and `/SYM64/` symbol tables, GNU `//` extended filenames, and BSD `#1/<len>`
/// extended filenames.
pub fn read_ar_archive(path: &Path) -> io::Result<Vec<ArMember>> {
    let bytes = fs::read(path)?;
    parse_ar_bytes(&bytes)
}

pub fn parse_ar_bytes(bytes: &[u8]) -> io::Result<Vec<ArMember>> {
    if bytes.len() < AR_MAGIC.len() || &bytes[..AR_MAGIC.len()] != AR_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a valid ar archive (bad magic)",
        ));
    }

    let mut pos = AR_MAGIC.len();
    let mut gnu_strtab: Option<&[u8]> = None;
    let mut members = Vec::new();

    while pos < bytes.len() {
        if pos + HEADER_LEN > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ar member header",
            ));
        }

        let hdr = &bytes[pos..pos + HEADER_LEN];
        pos += HEADER_LEN;

        if &hdr[58..60] != b"`\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ar member header magic",
            ));
        }

        let raw_name = std::str::from_utf8(&hdr[0..16])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let raw_size = std::str::from_utf8(&hdr[48..58])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .trim();
        let size: usize = raw_size.parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid ar member size '{raw_size}': {e}"),
            )
        })?;

        if pos + size > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ar member payload",
            ));
        }

        let payload = &bytes[pos..pos + size];
        pos += size;
        // Odd-sized members are padded with a single '\n' byte.
        if size % 2 == 1 && pos < bytes.len() {
            pos += 1;
        }

        let trimmed = raw_name.trim_end_matches(' ');

        // GNU symbol lookup tables — skipped; regenerated deterministically by `ar rcDs`.
        if trimmed == "/" || trimmed == "/SYM64/" || trimmed == "__.SYMDEF" || trimmed == "__.SYMDEF SORTED" {
            continue;
        }

        // GNU extended filename table.
        if trimmed == "//" {
            gnu_strtab = Some(payload);
            continue;
        }

        // BSD extended filename `#1/<len>`.
        if let Some(len_str) = trimmed.strip_prefix("#1/") {
            let name_len: usize = len_str.parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid BSD ar filename length '{len_str}': {e}"),
                )
            })?;
            if name_len > payload.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BSD ar filename length exceeds member payload",
                ));
            }
            let name_bytes = &payload[..name_len];
            let end = name_bytes
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(name_bytes.len());
            let name = std::str::from_utf8(&name_bytes[..end])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                .to_string();
            members.push(ArMember {
                name,
                data: payload[name_len..].to_vec(),
            });
            continue;
        }

        // GNU extended filename reference `/<offset>`.
        if let Some(off_str) = trimmed.strip_prefix('/') {
            let offset: usize = off_str.parse().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid GNU ar strtab offset '{off_str}': {e}"),
                )
            })?;
            let strtab = gnu_strtab.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GNU ar extended filename referenced before // table",
                )
            })?;
            if offset >= strtab.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GNU ar strtab offset out of bounds",
                ));
            }
            let rest = &strtab[offset..];
            let end = rest
                .iter()
                .position(|&b| b == b'/' || b == b'\n' || b == 0)
                .unwrap_or(rest.len());
            let name = std::str::from_utf8(&rest[..end])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                .to_string();
            members.push(ArMember {
                name,
                data: payload.to_vec(),
            });
            continue;
        }

        // Standard member name (strip GNU trailing '/').
        let name = trimmed.strip_suffix('/').unwrap_or(trimmed).to_string();
        members.push(ArMember {
            name,
            data: payload.to_vec(),
        });
    }

    Ok(members)
}

/// Validates that member names are safe relative filenames with no duplicates.
pub fn validate_member_names(names: &[String]) -> io::Result<()> {
    let mut seen = HashSet::with_capacity(names.len());
    for name in names {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsafe ar member name: {name:?}"),
            ));
        }
        if !seen.insert(name.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("duplicate ar member name: {name:?}"),
            ));
        }
    }
    Ok(())
}

/// Deterministically packs `member_names` (located inside `stage_dir`) using
/// `ar rcDs` into a temp file beside `output`, then atomically `rename()`s over `output`.
pub fn write_deterministic_ar(
    stage_dir: &Path,
    member_names: &[String],
    output: &Path,
) -> io::Result<()> {
    if member_names.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot pack empty ar archive",
        ));
    }
    validate_member_names(member_names)?;

    let out_dir = output
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "output has no parent dir"))?;
    fs::create_dir_all(out_dir)?;

    let out_name = output
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive.rlib");
    let tmp_out = unique_temp_path(out_dir, out_name);
    let tmp_out_abs = if tmp_out.is_absolute() {
        tmp_out.clone()
    } else {
        std::env::current_dir()?.join(&tmp_out)
    };

    let mut cmd = Command::new("ar");
    cmd.current_dir(stage_dir)
        .env("LC_ALL", "C")
        .arg("rcDs")
        .arg(&tmp_out_abs)
        .args(member_names);

    let output_res = cmd.output();
    match output_res {
        Ok(out) if out.status.success() => {
            if let Err(e) = fs::rename(&tmp_out_abs, output) {
                let _ = fs::remove_file(&tmp_out_abs);
                return Err(e);
            }
            Ok(())
        }
        Ok(out) => {
            let _ = fs::remove_file(&tmp_out_abs);
            Err(io::Error::other(format!(
                "ar rcDs failed (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_out_abs);
            Err(e)
        }
    }
}
