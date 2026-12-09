//! Pure stdlib deterministic POSIX/GNU tar writer (uid=0, gid=0, mtime=0).

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn write_archive(dest: &Path, paths: &[String]) -> io::Result<()> {
    let mut file = File::create(dest)?;
    for raw in paths {
        let p = Path::new(raw);
        let arcname = raw.trim_start_matches('/');
        add_recursive(&mut file, p, arcname)?;
    }
    // End-of-archive: two 512-byte zero blocks.
    file.write_all(&[0u8; 1024])?;
    file.flush()
}

fn add_recursive<W: Write>(w: &mut W, path: &Path, arcname: &str) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)?;
        let target_str = target.to_string_lossy();
        write_entry_header(w, arcname, b'2', 0, 0o777, Some(&target_str))?;
    } else if ft.is_dir() {
        let dir_name = if arcname.ends_with('/') {
            arcname.to_string()
        } else {
            format!("{arcname}/")
        };
        let mode = meta.permissions().mode() & 0o7777;
        write_entry_header(w, &dir_name, b'5', 0, mode, None)?;
        let mut entries: Vec<_> = fs::read_dir(path)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let child_arc = format!(
                "{}/{}",
                arcname.trim_end_matches('/'),
                name.to_string_lossy()
            );
            add_recursive(w, &entry.path(), &child_arc)?;
        }
    } else if ft.is_file() {
        let size = meta.len();
        let mode = meta.permissions().mode() & 0o7777;
        write_entry_header(w, arcname, b'0', size, mode, None)?;
        let mut src = File::open(path)?;
        io::copy(&mut src, w)?;
        let rem = (size % 512) as usize;
        if rem != 0 {
            let pad = [0u8; 512];
            w.write_all(&pad[..512 - rem])?;
        }
    }
    Ok(())
}

fn write_entry_header<W: Write>(
    w: &mut W,
    name: &str,
    typeflag: u8,
    size: u64,
    mode: u32,
    linkname: Option<&str>,
) -> io::Result<()> {
    // Use GNU LongLink ('L'/'K') headers when path or link target exceeds 100 bytes.
    if name.len() > 100 {
        let mut data = name.as_bytes().to_vec();
        data.push(0);
        write_raw_header(w, "././@LongLink", b'L', data.len() as u64, 0o644, "")?;
        w.write_all(&data)?;
        let rem = data.len() % 512;
        if rem != 0 {
            w.write_all(&[0u8; 512][..512 - rem])?;
        }
    }
    if let Some(link) = linkname {
        if link.len() > 100 {
            let mut data = link.as_bytes().to_vec();
            data.push(0);
            write_raw_header(w, "././@LongLink", b'K', data.len() as u64, 0o644, "")?;
            w.write_all(&data)?;
            let rem = data.len() % 512;
            if rem != 0 {
                w.write_all(&[0u8; 512][..512 - rem])?;
            }
        }
    }
    let short_name = if name.len() > 100 { &name[..100] } else { name };
    let short_link = match linkname {
        Some(l) if l.len() > 100 => &l[..100],
        Some(l) => l,
        None => "",
    };
    write_raw_header(w, short_name, typeflag, size, mode, short_link)
}

fn write_raw_header<W: Write>(
    w: &mut W,
    name: &str,
    typeflag: u8,
    size: u64,
    mode: u32,
    linkname: &str,
) -> io::Result<()> {
    let mut hdr = [0u8; 512];
    let nb = name.as_bytes();
    hdr[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
    write_octal(&mut hdr[100..108], mode as u64);
    write_octal(&mut hdr[108..116], 0); // uid = 0
    write_octal(&mut hdr[116..124], 0); // gid = 0
    write_octal(&mut hdr[124..136], size);
    write_octal(&mut hdr[136..148], 0); // mtime = 0
    for b in &mut hdr[148..156] {
        *b = b' ';
    }
    hdr[156] = typeflag;
    let lb = linkname.as_bytes();
    hdr[157..157 + lb.len().min(100)].copy_from_slice(&lb[..lb.len().min(100)]);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let chk = format!("{chksum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk.as_bytes());
    w.write_all(&hdr)
}

fn write_octal(slot: &mut [u8], val: u64) {
    let width = slot.len() - 1;
    let s = format!("{val:0width$o}");
    let sb = s.as_bytes();
    let copy_len = sb.len().min(width);
    slot[..copy_len].copy_from_slice(&sb[sb.len() - copy_len..]);
    slot[width] = 0;
}
