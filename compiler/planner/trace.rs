//! Trace filesystem accesses under /src by a workspace build script and all
//! of its child processes during Cargo planning (plan.sh partial).
//!
//!   trace-script <real-binary> [args...]
//!
//! When TRACE_SCRIPTS_OUT is unset or empty, execs <real-binary> directly with
//! zero overhead. Otherwise traces path-taking and directory-reading syscalls
//! via ptrace and appends deduplicated records to TRACE_SCRIPTS_OUT:
//!   DIR\t/src/...       (directory opened with O_DIRECTORY or read via getdents)
//!   PATH\t/src/...      (path probed/opened/statted/readlinked/executed)
//!   UNSUPPORTED         (ptrace unavailable or unsupported arch -> fall back)

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::ffi::{CString, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{exit, Command};

pub fn run(raw: &[OsString]) -> ! {
    if raw.is_empty() {
        eprintln!("usage: planner trace <program> [args...]");
        exit(2);
    }
    let program = raw[0].clone();
    let args: Vec<OsString> = raw[1..].to_vec();

    let out_path = match env::var_os("TRACE_SCRIPTS_OUT") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => {
            let err = Command::new(&program).args(&args).exec();
            eprintln!("trace-script exec {}: {err}", Path::new(&program).display());
            exit(127);
        }
    };

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        append_lines(&out_path, &["UNSUPPORTED".to_string()]);
        let err = Command::new(&program).args(&args).exec();
        eprintln!("trace-script exec {}: {err}", Path::new(&program).display());
        exit(127);
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    run_traced(&program, &args, &out_path);
}

#[cfg(unix)]
fn flock_file(file: &File, op: i32) -> bool {
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const EINTR: i32 = 4;
    let fd = file.as_raw_fd();
    loop {
        if unsafe { flock(fd, op) } == 0 {
            return true;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(EINTR) {
            continue;
        }
        return false;
    }
}

pub(crate) fn append_lines(out_path: &Path, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let mut buf = String::new();
    for line in lines {
        buf.push_str(line);
        buf.push('\n');
    }
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(out_path) else {
        return;
    };
    #[cfg(unix)]
    let locked = {
        const LOCK_EX: i32 = 2;
        flock_file(&f, LOCK_EX)
    };
    let _ = f.write_all(buf.as_bytes());
    let _ = f.flush();
    #[cfg(unix)]
    if locked {
        const LOCK_UN: i32 = 8;
        let _ = flock_file(&f, LOCK_UN);
    }
}

/// Per-TID syscall entry/exit parity tracker for ptrace loops.
#[derive(Default)]
pub(crate) struct TraceState {
    in_syscall: HashMap<i32, bool>,
}

impl TraceState {
    pub(crate) fn insert_initial(&mut self, pid: i32) {
        self.in_syscall.insert(pid, false);
    }

    pub(crate) fn contains(&self, pid: i32) -> bool {
        self.in_syscall.contains_key(&pid)
    }

    pub(crate) fn on_exit(&mut self, pid: i32) {
        self.in_syscall.remove(&pid);
    }

    /// Record a `SIGTRAP | 0x80` stop. Returns `true` on syscall entry
    /// (caller should inspect syscall arguments) and `false` on syscall exit.
    pub(crate) fn on_syscall_stop(&mut self, pid: i32) -> bool {
        let entry = self.in_syscall.entry(pid).or_insert(false);
        if !*entry {
            *entry = true;
            true
        } else {
            *entry = false;
            false
        }
    }

    /// Handle `PTRACE_EVENT_EXEC`.
    ///
    /// When a non-leader thread calls `execve`/`execveat`, Linux reassigns its
    /// TID to the thread group leader's PID (`pid`) before delivering
    /// `PTRACE_EVENT_EXEC` and reports the former TID via `PTRACE_GETEVENTMSG`.
    /// Regardless of the former leader's state, the execing thread is inside
    /// `execve` and its next `SIGTRAP | 0x80` stop is the `execve` exit-stop.
    pub(crate) fn on_exec_event(&mut self, pid: i32, old_tid: Option<i32>) {
        if let Some(old) = old_tid {
            if old > 0 && old != pid {
                self.in_syscall.remove(&old);
            }
        }
        self.in_syscall.insert(pid, true);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[allow(non_camel_case_types)]
mod linux {
    use super::*;

    type c_char = std::ffi::c_char;
    type c_int = i32;
    type c_long = isize;
    type c_ulong = usize;
    type c_void = std::ffi::c_void;
    type pid_t = i32;

    const PTRACE_TRACEME: c_int = 0;
    const PTRACE_PEEKDATA: c_int = 2;
    const PTRACE_SYSCALL: c_int = 24;
    const PTRACE_SETOPTIONS: c_int = 0x4200;
    const PTRACE_GETEVENTMSG: c_int = 0x4201;
    const PTRACE_EVENT_EXEC: c_int = 4;
    #[cfg(target_arch = "x86_64")]
    const PTRACE_GETREGS: c_int = 12;
    #[cfg(target_arch = "aarch64")]
    const PTRACE_GETREGSET: c_int = 0x4204;
    #[cfg(target_arch = "aarch64")]
    const NT_PRSTATUS: c_ulong = 1;

    const PTRACE_O_TRACESYSGOOD: c_ulong = 0x00000001;
    const PTRACE_O_TRACEFORK: c_ulong = 0x00000002;
    const PTRACE_O_TRACEVFORK: c_ulong = 0x00000004;
    const PTRACE_O_TRACECLONE: c_ulong = 0x00000008;
    const PTRACE_O_TRACEEXEC: c_ulong = 0x00000010;
    const PTRACE_O_EXITKILL: c_ulong = 0x00100000;

    const EINTR: c_int = 4;
    const SIGSTOP: c_int = 19;
    const SIGTRAP: c_int = 5;
    const __WALL: c_int = 0x40000000;
    const AT_FDCWD: i64 = -100;
    const AT_EMPTY_PATH: u64 = 0x1000;

    #[cfg(target_arch = "x86_64")]
    const O_DIRECTORY: u64 = 0o200000;
    #[cfg(target_arch = "aarch64")]
    const O_DIRECTORY: u64 = 0o40000;

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    #[derive(Default)]
    struct UserRegs {
        r15: u64, r14: u64, r13: u64, r12: u64,
        rbp: u64, rbx: u64, r11: u64, r10: u64,
        r9: u64, r8: u64, rax: u64, rcx: u64,
        rdx: u64, rsi: u64, rdi: u64, orig_rax: u64,
        rip: u64, cs: u64, eflags: u64, rsp: u64,
        ss: u64, fs_base: u64, gs_base: u64,
        ds: u64, es: u64, fs: u64, gs: u64,
    }

    #[cfg(target_arch = "aarch64")]
    #[repr(C)]
    #[derive(Default)]
    struct UserRegs {
        regs: [u64; 31],
        sp: u64,
        pc: u64,
        pstate: u64,
    }

    #[cfg(target_arch = "aarch64")]
    #[repr(C)]
    struct IoVec {
        iov_base: *mut c_void,
        iov_len: usize,
    }

    extern "C" {
        fn fork() -> pid_t;
        fn waitpid(pid: pid_t, status: *mut c_int, options: c_int) -> pid_t;
        fn raise(sig: c_int) -> c_int;
        fn ptrace(request: c_int, pid: pid_t, addr: *mut c_void, data: *mut c_void) -> c_long;
        fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
        fn _exit(status: c_int) -> !;
        // Provided by both glibc and musl on Linux; required to clear errno
        // before PTRACE_PEEKDATA, which may legitimately return -1 as data.
        fn __errno_location() -> *mut c_int;
    }

    fn clear_errno() {
        unsafe { *__errno_location() = 0; }
    }

    fn last_errno() -> c_int {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    fn wifexited(s: c_int) -> bool { (s & 0x7f) == 0 }
    fn wexitstatus(s: c_int) -> c_int { (s >> 8) & 0xff }
    fn wifsignaled(s: c_int) -> bool { ((s & 0x7f) + 1) as i8 >= 2 }
    fn wtermsig(s: c_int) -> c_int { s & 0x7f }
    fn wifstopped(s: c_int) -> bool { (s & 0xff) == 0x7f }
    fn wstopsig(s: c_int) -> c_int { (s >> 8) & 0xff }

    fn get_syscall_regs(pid: pid_t) -> Option<(u64, [u64; 6])> {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            let mut r = UserRegs::default();
            if ptrace(PTRACE_GETREGS, pid, std::ptr::null_mut(), (&mut r as *mut UserRegs) as *mut c_void) < 0 {
                return None;
            }
            Some((r.orig_rax, [r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9]))
        }
        #[cfg(target_arch = "aarch64")]
        unsafe {
            let mut r = UserRegs::default();
            let mut iov = IoVec {
                iov_base: (&mut r as *mut UserRegs) as *mut c_void,
                iov_len: std::mem::size_of::<UserRegs>(),
            };
            if ptrace(PTRACE_GETREGSET, pid, NT_PRSTATUS as *mut c_void, (&mut iov as *mut IoVec) as *mut c_void) < 0 {
                return None;
            }
            Some((r.regs[8], [r.regs[0], r.regs[1], r.regs[2], r.regs[3], r.regs[4], r.regs[5]]))
        }
    }

    fn read_cstr(pid: pid_t, addr: u64) -> Option<String> {
        if addr == 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(128);
        let word_size = std::mem::size_of::<c_long>();
        // Align first read down to word boundary.
        let misalign = (addr as usize) % word_size;
        let mut aligned = addr - (misalign as u64);
        let mut skip = misalign;
        while bytes.len() < 4096 {
            clear_errno();
            let word = unsafe { ptrace(PTRACE_PEEKDATA, pid, aligned as *mut c_void, std::ptr::null_mut()) };
            if word == -1 && last_errno() != 0 {
                return None;
            }
            let raw = word.to_ne_bytes();
            for &b in &raw[skip..] {
                if b == 0 {
                    return String::from_utf8(bytes).ok();
                }
                bytes.push(b);
            }
            skip = 0;
            aligned += word_size as u64;
        }
        String::from_utf8(bytes).ok()
    }

    fn read_u64(pid: pid_t, addr: u64) -> Option<u64> {
        if addr == 0 {
            return None;
        }
        let word_size = std::mem::size_of::<c_long>();
        let misalign = (addr as usize) % word_size;
        let mut cur = addr - (misalign as u64);
        let mut skip = misalign;
        let mut buf = [0u8; 8];
        let mut filled = 0;
        while filled < 8 {
            clear_errno();
            let word = unsafe { ptrace(PTRACE_PEEKDATA, pid, cur as *mut c_void, std::ptr::null_mut()) };
            if word == -1 && last_errno() != 0 {
                return None;
            }
            let raw = word.to_ne_bytes();
            let take = (raw.len() - skip).min(8 - filled);
            buf[filled..filled + take].copy_from_slice(&raw[skip..skip + take]);
            filled += take;
            skip = 0;
            cur += word_size as u64;
        }
        Some(u64::from_ne_bytes(buf))
    }

    fn fd_path(pid: pid_t, dirfd: i64) -> Option<PathBuf> {
        if dirfd == AT_FDCWD {
            fs::read_link(format!("/proc/{pid}/cwd")).ok()
        } else if dirfd >= 0 {
            fs::read_link(format!("/proc/{pid}/fd/{dirfd}")).ok()
        } else {
            None
        }
    }

    fn lexical_norm(base: &Path, rel: &Path) -> PathBuf {
        let joined = if rel.is_absolute() {
            rel.to_path_buf()
        } else {
            base.join(rel)
        };
        let mut out = PathBuf::new();
        for comp in joined.components() {
            match comp {
                Component::Prefix(p) => out.push(p.as_os_str()),
                Component::RootDir => out.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => { out.pop(); }
                Component::Normal(s) => out.push(s),
            }
        }
        out
    }

    fn record_path(
        records: &mut BTreeSet<String>,
        pid: pid_t,
        dirfd: i64,
        ptr: u64,
        is_dir: bool,
        allow_empty: bool,
    ) {
        let Some(raw) = read_cstr(pid, ptr) else { return };
        let resolved = if raw.is_empty() {
            if !allow_empty {
                return;
            }
            let Some(base) = fd_path(pid, dirfd) else { return };
            lexical_norm(Path::new("/"), &base)
        } else {
            let p = Path::new(&raw);
            if p.is_absolute() {
                lexical_norm(Path::new("/"), p)
            } else {
                let Some(base) = fd_path(pid, dirfd) else { return };
                lexical_norm(&base, p)
            }
        };
        if resolved == Path::new("/src") || resolved.starts_with("/src") {
            let tag = if is_dir { "DIR" } else { "PATH" };
            records.insert(format!("{tag}\t{}", resolved.display()));
        }
    }

    fn inspect_syscall(pid: pid_t, records: &mut BTreeSet<String>) {
        let Some((nr, a)) = get_syscall_regs(pid) else { return };
        #[cfg(target_arch = "x86_64")]
        match nr {
            2 => record_path(records, pid, AT_FDCWD, a[0], (a[1] & O_DIRECTORY) != 0, false), // open
            4 | 6 | 21 | 59 | 80 | 89 => record_path(records, pid, AT_FDCWD, a[0], false, false), // stat, lstat, access, execve, chdir, readlink
            257 => record_path(records, pid, a[0] as i32 as i64, a[1], (a[2] & O_DIRECTORY) != 0, false), // openat
            262 => record_path(records, pid, a[0] as i32 as i64, a[1], false, (a[3] & AT_EMPTY_PATH) != 0), // newfstatat
            267 => record_path(records, pid, a[0] as i32 as i64, a[1], false, true), // readlinkat
            269 | 439 => record_path(records, pid, a[0] as i32 as i64, a[1], false, false), // faccessat, faccessat2
            322 => record_path(records, pid, a[0] as i32 as i64, a[1], false, (a[4] & AT_EMPTY_PATH) != 0), // execveat
            332 => record_path(records, pid, a[0] as i32 as i64, a[1], false, (a[2] & AT_EMPTY_PATH) != 0), // statx
            437 => {
                // openat2(dirfd, pathname, struct open_how *how, size_t size)
                // First field of struct open_how (offset 0) is u64 flags.
                let is_dir = a[3] >= 8
                    && read_u64(pid, a[2]).is_some_and(|flags| (flags & O_DIRECTORY) != 0);
                record_path(records, pid, a[0] as i32 as i64, a[1], is_dir, false);
            }
            78 | 217 => {
                // getdents, getdents64
                if let Some(dir) = fd_path(pid, a[0] as i32 as i64) {
                    let norm = lexical_norm(Path::new("/"), &dir);
                    if norm == Path::new("/src") || norm.starts_with("/src") {
                        records.insert(format!("DIR\t{}", norm.display()));
                    }
                }
            }
            _ => {}
        }
        #[cfg(target_arch = "aarch64")]
        match nr {
            56 => record_path(records, pid, a[0] as i32 as i64, a[1], (a[2] & O_DIRECTORY) != 0, false), // openat
            48 | 439 => record_path(records, pid, a[0] as i32 as i64, a[1], false, false), // faccessat, faccessat2
            78 => record_path(records, pid, a[0] as i32 as i64, a[1], false, true), // readlinkat
            79 => record_path(records, pid, a[0] as i32 as i64, a[1], false, (a[3] & AT_EMPTY_PATH) != 0), // newfstatat
            281 => record_path(records, pid, a[0] as i32 as i64, a[1], false, (a[4] & AT_EMPTY_PATH) != 0), // execveat
            291 => record_path(records, pid, a[0] as i32 as i64, a[1], false, (a[2] & AT_EMPTY_PATH) != 0), // statx
            437 => {
                // openat2(dirfd, pathname, struct open_how *how, size_t size)
                let is_dir = a[3] >= 8
                    && read_u64(pid, a[2]).is_some_and(|flags| (flags & O_DIRECTORY) != 0);
                record_path(records, pid, a[0] as i32 as i64, a[1], is_dir, false);
            }
            49 | 221 => record_path(records, pid, AT_FDCWD, a[0], false, false), // chdir, execve
            61 => {
                // getdents64
                if let Some(dir) = fd_path(pid, a[0] as i32 as i64) {
                    let norm = lexical_norm(Path::new("/"), &dir);
                    if norm == Path::new("/src") || norm.starts_with("/src") {
                        records.insert(format!("DIR\t{}", norm.display()));
                    }
                }
            }
            _ => {}
        }
    }

    pub fn run_traced(program: &OsString, args: &[OsString], out_path: &Path) -> ! {
        let Ok(prog_c) = CString::new(program.as_bytes()) else {
            eprintln!("trace-script: program path contains interior NUL byte");
            exit(127);
        };
        let mut argv_c: Vec<CString> = Vec::with_capacity(args.len() + 1);
        argv_c.push(prog_c.clone());
        for a in args {
            let Ok(arg_c) = CString::new(a.as_bytes()) else {
                eprintln!("trace-script: argument contains interior NUL byte");
                exit(127);
            };
            argv_c.push(arg_c);
        }
        let mut argv_ptrs: Vec<*const c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let child = unsafe { fork() };
        if child < 0 {
            append_lines(out_path, &["UNSUPPORTED".to_string()]);
            let err = Command::new(program).args(args).exec();
            eprintln!("trace-script exec: {err}");
            exit(127);
        }
        if child == 0 {
            unsafe {
                if ptrace(PTRACE_TRACEME, 0, std::ptr::null_mut(), std::ptr::null_mut()) < 0 {
                    _exit(125);
                }
                raise(SIGSTOP);
                execvp(prog_c.as_ptr(), argv_ptrs.as_ptr());
                _exit(127);
            }
        }

        let mut status: c_int = 0;
        let r = unsafe { waitpid(child, &mut status, 0) };
        if r < 0 || !wifstopped(status) {
            // ptrace(PTRACE_TRACEME) likely failed with EPERM (exit 125).
            append_lines(out_path, &["UNSUPPORTED".to_string()]);
            let err = Command::new(program).args(args).exec();
            eprintln!("trace-script fallback exec: {err}");
            exit(127);
        }

        let opts = PTRACE_O_TRACESYSGOOD
            | PTRACE_O_TRACEFORK
            | PTRACE_O_TRACEVFORK
            | PTRACE_O_TRACECLONE
            | PTRACE_O_TRACEEXEC
            | PTRACE_O_EXITKILL;
        if unsafe { ptrace(PTRACE_SETOPTIONS, child, std::ptr::null_mut(), opts as *mut c_void) } < 0 {
            let _ = unsafe { ptrace(PTRACE_SYSCALL, child, std::ptr::null_mut(), std::ptr::null_mut()) };
            append_lines(out_path, &["UNSUPPORTED".to_string()]);
        }

        let mut state = TraceState::default();
        state.insert_initial(child);
        let mut records: BTreeSet<String> = BTreeSet::new();
        if let (Ok(manifest_dir), Ok(out_dir)) = (env::var("CARGO_MANIFEST_DIR"), env::var("OUT_DIR")) {
            records.insert(format!("SCRIPT\t{manifest_dir}\t{out_dir}"));
        }
        let mut child_code: c_int = 1;

        unsafe {
            ptrace(PTRACE_SYSCALL, child, std::ptr::null_mut(), std::ptr::null_mut());
        }

        loop {
            let mut st: c_int = 0;
            let pid = unsafe { waitpid(-1, &mut st, __WALL) };
            if pid < 0 {
                if last_errno() == EINTR {
                    continue;
                }
                break; // ECHILD: all children exited
            }
            if wifexited(st) {
                if pid == child {
                    child_code = wexitstatus(st);
                }
                state.on_exit(pid);
                continue;
            }
            if wifsignaled(st) {
                if pid == child {
                    child_code = 128 + wtermsig(st);
                }
                state.on_exit(pid);
                continue;
            }
            if wifstopped(st) {
                let sig = wstopsig(st);
                let event = (st >> 16) & 0xffff;
                if sig == (SIGTRAP | 0x80) {
                    if state.on_syscall_stop(pid) {
                        inspect_syscall(pid, &mut records);
                    }
                    unsafe { ptrace(PTRACE_SYSCALL, pid, std::ptr::null_mut(), std::ptr::null_mut()); }
                } else if sig == SIGTRAP && event != 0 {
                    // PTRACE_EVENT_{FORK,VFORK,CLONE,EXEC}
                    if event == PTRACE_EVENT_EXEC {
                        let mut msg: c_ulong = 0;
                        let old_tid = (unsafe {
                            ptrace(
                                PTRACE_GETEVENTMSG,
                                pid,
                                std::ptr::null_mut(),
                                (&mut msg as *mut c_ulong) as *mut c_void,
                            )
                        } == 0)
                            .then_some(msg as pid_t);
                        state.on_exec_event(pid, old_tid);
                    }
                    unsafe { ptrace(PTRACE_SYSCALL, pid, std::ptr::null_mut(), std::ptr::null_mut()); }
                } else if sig == SIGSTOP && !state.contains(pid) {
                    // Initial SIGSTOP of newly forked/cloned child.
                    state.insert_initial(pid);
                    unsafe { ptrace(PTRACE_SYSCALL, pid, std::ptr::null_mut(), std::ptr::null_mut()); }
                } else {
                    // Forward real signal to tracee.
                    let deliver = if sig == SIGTRAP { 0 } else { sig };
                    unsafe { ptrace(PTRACE_SYSCALL, pid, std::ptr::null_mut(), deliver as usize as *mut c_void); }
                }
            }
        }

        let lines: Vec<String> = records.into_iter().collect();
        append_lines(out_path, &lines);
        exit(child_code);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use linux::run_traced;
