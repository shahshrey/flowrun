//! OS layer: Win32 FFI (Job Objects, waits, file locks, local time, dynamic loading) and the
//! POSIX fallbacks. Only plain `extern "system"` imports from kernel32 (the GNU toolchain links
//! them through its import libraries; no raw-dylib).
#![allow(non_snake_case, clippy::upper_case_acronyms, dead_code)]

use std::ffi::c_void;
use std::fs::File;
use std::path::Path;

pub type Handle = *mut c_void;

#[cfg(windows)]
pub mod win {
    use super::*;
    #[repr(C)]
    #[derive(Default)]
    pub struct BasicLimit {
        pub per_process_user_time_limit: i64,
        pub per_job_user_time_limit: i64,
        pub limit_flags: u32,
        pub minimum_working_set_size: usize,
        pub maximum_working_set_size: usize,
        pub active_process_limit: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    pub struct IoCounters {
        pub c: [u64; 6],
    }
    #[repr(C)]
    #[derive(Default)]
    pub struct ExtLimit {
        pub basic: BasicLimit,
        pub io: IoCounters,
        pub process_memory_limit: usize,
        pub job_memory_limit: usize,
        pub peak_process_memory_used: usize,
        pub peak_job_memory_used: usize,
    }
    #[repr(C)]
    pub struct Overlapped {
        pub internal: usize,
        pub internal_high: usize,
        pub offset: u32,
        pub offset_high: u32,
        pub h_event: Handle,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct SystemTime {
        pub year: u16,
        pub month: u16,
        pub day_of_week: u16,
        pub day: u16,
        pub hour: u16,
        pub minute: u16,
        pub second: u16,
        pub ms: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
        pub fn SetInformationJobObject(job: Handle, class: i32, info: *mut c_void, len: u32) -> i32;
        pub fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        pub fn TerminateJobObject(job: Handle, code: u32) -> i32;
        pub fn TerminateProcess(process: Handle, code: u32) -> i32;
        pub fn CloseHandle(h: Handle) -> i32;
        pub fn GetLastError() -> u32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        pub fn GetProcessTimes(h: Handle, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        pub fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        pub fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
        pub fn LockFileEx(h: Handle, flags: u32, reserved: u32, lo: u32, hi: u32, ov: *mut Overlapped) -> i32;
        pub fn UnlockFileEx(h: Handle, reserved: u32, lo: u32, hi: u32, ov: *mut Overlapped) -> i32;
        pub fn FileTimeToSystemTime(ft: *const u64, st: *mut SystemTime) -> i32;
        pub fn SystemTimeToTzSpecificLocalTime(tz: *const c_void, utc: *const SystemTime, local: *mut SystemTime) -> i32;
        pub fn LoadLibraryExA(name: *const u8, file: Handle, flags: u32) -> Handle;
        pub fn LoadLibraryA(name: *const u8) -> Handle;
        pub fn GetModuleHandleA(name: *const u8) -> Handle;
        pub fn GetProcAddress(module: Handle, name: *const u8) -> *mut c_void;
        pub fn GetStdHandle(which: u32) -> Handle;
        pub fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
    }

    pub const WAIT_OBJECT_0: u32 = 0;
    pub const WAIT_TIMEOUT: u32 = 0x102;
    pub const INFINITE: u32 = 0xFFFF_FFFF;
    pub const PROCESS_TERMINATE: u32 = 1;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const SYNCHRONIZE: u32 = 0x10_0000;
    pub const CREATE_SUSPENDED: u32 = 0x0000_0004;
    pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    pub const DETACHED_PROCESS: u32 = 0x0000_0008;
    pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    pub const JOB_KILL_ON_CLOSE: u32 = 0x0000_2000;
    pub const JOB_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    pub const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
    pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
    pub const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
}

// ------------------------------------------------------------------------- local time
#[cfg(windows)]
pub fn local_time(ts: f64) -> (u32, u32, u32, u32, u32, u32) {
    use win::*;
    let ft: u64 = ((ts * 10_000_000.0) as i64 + 116_444_736_000_000_000) as u64;
    let mut utc = SystemTime::default();
    let mut loc = SystemTime::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0 {
            return (1970, 1, 1, 0, 0, 0);
        }
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 {
            loc = utc;
        }
    }
    (loc.year as u32, loc.month as u32, loc.day as u32, loc.hour as u32, loc.minute as u32, loc.second as u32)
}

#[cfg(unix)]
pub fn local_time(ts: f64) -> (u32, u32, u32, u32, u32, u32) {
    extern "C" {
        fn localtime_r(t: *const i64, out: *mut i32) -> *mut i32;
    }
    let t = ts.floor() as i64;
    let mut buf = [0i32; 32];
    unsafe {
        if localtime_r(&t, buf.as_mut_ptr()).is_null() {
            return (1970, 1, 1, 0, 0, 0);
        }
    }
    ((buf[5] + 1900) as u32, (buf[4] + 1) as u32, buf[3] as u32, buf[2] as u32, buf[1] as u32, buf[0] as u32)
}

// ------------------------------------------------------------------------- file locks
/// Exclusive, non-blocking lock of byte 0 (compatible with Python's msvcrt.locking LK_NBLCK).
#[cfg(windows)]
pub fn try_lock(f: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use win::*;
    let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: std::ptr::null_mut() };
    unsafe { LockFileEx(f.as_raw_handle() as Handle, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut ov) != 0 }
}

#[cfg(windows)]
pub fn unlock(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use win::*;
    let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: std::ptr::null_mut() };
    unsafe {
        UnlockFileEx(f.as_raw_handle() as Handle, 0, 1, 0, &mut ov);
    }
}

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
}

#[cfg(unix)]
pub fn try_lock(f: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    unsafe { flock(f.as_raw_fd(), 2 | 4) == 0 } // LOCK_EX | LOCK_NB
}

#[cfg(unix)]
pub fn unlock(f: &File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        flock(f.as_raw_fd(), 8);
    }
}

// ------------------------------------------------------------------------- dynamic loading
pub struct Lib(Handle);
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

impl Lib {
    #[cfg(windows)]
    pub fn open_sqlite() -> Option<Lib> {
        use win::*;
        unsafe {
            let h = LoadLibraryExA(b"winsqlite3.dll\0".as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if !h.is_null() {
                return Some(Lib(h));
            }
            let h = LoadLibraryA(b"sqlite3.dll\0".as_ptr());
            (!h.is_null()).then_some(Lib(h))
        }
    }

    #[cfg(unix)]
    pub fn open_sqlite() -> Option<Lib> {
        extern "C" {
            fn dlopen(name: *const u8, flags: i32) -> Handle;
        }
        for n in [
            &b"libsqlite3.so.0\0"[..],
            b"libsqlite3.so\0",
            b"/usr/lib/x86_64-linux-gnu/libsqlite3.so.0\0",
            b"/usr/lib/aarch64-linux-gnu/libsqlite3.so.0\0",
            b"libsqlite3.dylib\0",
            b"/usr/lib/libsqlite3.dylib\0",
            b"/opt/homebrew/opt/sqlite/lib/libsqlite3.dylib\0",
        ] {
            let h = unsafe { dlopen(n.as_ptr(), 2) };
            if !h.is_null() {
                return Some(Lib(h));
            }
        }
        None
    }

    #[cfg(windows)]
    pub fn sym(&self, name: &str) -> *mut c_void {
        let c = format!("{name}\0");
        unsafe { win::GetProcAddress(self.0, c.as_ptr()) }
    }

    #[cfg(unix)]
    pub fn sym(&self, name: &str) -> *mut c_void {
        extern "C" {
            fn dlsym(h: Handle, name: *const u8) -> *mut c_void;
        }
        let c = format!("{name}\0");
        unsafe { dlsym(self.0, c.as_ptr()) }
    }
}

// ------------------------------------------------------------------------- Job Objects
// Unit-test hooks (never set by the binary): make job creation / assignment fail, to prove the
// fail-closed path. They can only make containment fail, never bypass it.
thread_local! {
    pub static TEST_FAIL_JOB: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub static TEST_FAIL_ASSIGN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(windows)]
pub struct Job(pub Handle);
#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
unsafe impl Sync for Job {}

#[cfg(windows)]
impl Job {
    /// A fresh, non-inheritable Job Object that kills its processes when its last handle closes.
    /// Err(winerror) when the API fails.
    pub fn kill_on_close() -> Result<Job, u32> {
        use win::*;
        if TEST_FAIL_JOB.with(|c| c.get()) {
            return Err(5); // unit-test hook: simulate a job that cannot be created
        }
        unsafe {
            let h = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if h.is_null() {
                return Err(GetLastError());
            }
            let mut info = ExtLimit::default();
            info.basic.limit_flags = JOB_KILL_ON_CLOSE;
            if SetInformationJobObject(h, JOB_EXTENDED_LIMIT_INFORMATION, &mut info as *mut _ as *mut c_void,
                                       std::mem::size_of::<ExtLimit>() as u32) == 0 {
                let e = GetLastError();
                CloseHandle(h);
                return Err(e);
            }
            Ok(Job(h))
        }
    }

    pub fn assign(&self, process: Handle) -> Result<(), u32> {
        if TEST_FAIL_ASSIGN.with(|c| c.get()) {
            return Err(5); // unit-test hook: simulate a parent job that forbids nesting
        }
        unsafe {
            if win::AssignProcessToJobObject(self.0, process) == 0 {
                Err(win::GetLastError())
            } else {
                Ok(())
            }
        }
    }

    pub fn terminate(&self) -> bool {
        unsafe { win::TerminateJobObject(self.0, 1) != 0 }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // KILL_ON_JOB_CLOSE: closing the last handle kills anything still in the job.
        unsafe {
            win::CloseHandle(self.0);
        }
    }
}

/// NtResumeProcess(handle) == 0
#[cfg(windows)]
pub fn resume_process(process: Handle) -> bool {
    use std::sync::OnceLock;
    type F = unsafe extern "system" fn(Handle) -> i32;
    static F_: OnceLock<usize> = OnceLock::new();
    let f = *F_.get_or_init(|| unsafe {
        let m = win::GetModuleHandleA(b"ntdll.dll\0".as_ptr());
        if m.is_null() { 0 } else { win::GetProcAddress(m, b"NtResumeProcess\0".as_ptr()) as usize }
    });
    if f == 0 {
        return false;
    }
    let f: F = unsafe { std::mem::transmute::<usize, F>(f) };
    unsafe { f(process) == 0 }
}

/// Wait for a process handle up to `ms` (u32::MAX = forever). true = it exited.
#[cfg(windows)]
pub fn wait_handle(h: Handle, ms: u32) -> bool {
    unsafe { win::WaitForSingleObject(h, ms) == win::WAIT_OBJECT_0 }
}

/// When the process was created; "" if that is unknown. Two processes with one id never share it.
#[cfg(windows)]
pub fn start_of(h: Handle) -> String {
    let (mut created, mut a, mut b, mut c) = (0u64, 0u64, 0u64, 0u64);
    match unsafe { win::GetProcessTimes(h, &mut created, &mut a, &mut b, &mut c) } {
        0 => String::new(),
        _ => created.to_string(),
    }
}

/// End the process with this id if it also has this start time. None: there is none (any more).
/// Some(false): still there after `ms`. While the handle is open, the id cannot be used again.
#[cfg(windows)]
pub fn end_process(pid: u32, start: &str, ms: u32) -> Option<bool> {
    use win::*;
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return None;
        }
        let alive = !start.is_empty() && start_of(h) == start && !wait_handle(h, 0);
        let ended = alive.then(|| {
            TerminateProcess(h, 1);
            wait_handle(h, ms)
        });
        CloseHandle(h);
        ended
    }
}

#[cfg(windows)]
pub fn boot_id() -> String {
    String::new()
}

/// Make this process's std handles non-inheritable (Python's close_fds): children always get
/// explicit stdio, and a detached runner must not keep the launching shell's pipes open (a
/// caller capturing `start --detach` output would otherwise wait for the whole run).
#[cfg(windows)]
pub fn std_handles_not_inheritable() {
    for which in [0xFFFF_FFF6u32, 0xFFFF_FFF5, 0xFFFF_FFF4] {
        unsafe {
            let h = win::GetStdHandle(which);
            if !h.is_null() && h as isize != -1 {
                win::SetHandleInformation(h, 1 /* HANDLE_FLAG_INHERIT */, 0);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn std_handles_not_inheritable() {}

// ------------------------------------------------------------------------- signal handling & setsid
static SIGNALS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// SIGINT / SIGTERM arrived: runs abort (finally steps still run).
pub fn interrupted() -> bool {
    SIGNALS.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// A second signal arrived: kill finally steps too.
pub fn force_quit() -> bool {
    SIGNALS.load(std::sync::atomic::Ordering::SeqCst) > 1
}

#[cfg(unix)]
extern "C" fn on_signal(_sig: i32) {
    SIGNALS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(unix)]
pub fn install_signal_handlers() {
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(2, on_signal);  // SIGINT
        signal(15, on_signal); // SIGTERM
    }
}

#[cfg(not(unix))]
pub fn install_signal_handlers() {}

#[cfg(unix)]
pub fn setsid() {
    extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        setsid();
    }
}

// ------------------------------------------------------------------------- process groups (POSIX)
#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Signal a whole process group.
#[cfg(unix)]
pub fn killpg(pgid: u32, sig: i32) {
    if pgid > 1 {
        unsafe {
            kill(-(pgid as i32), sig);
        }
    }
}

#[cfg(unix)]
pub fn kill_one(pid: u32, sig: i32) {
    if pid > 1 {
        unsafe {
            kill(pid as i32, sig);
        }
    }
}

/// The processes of a group that still run (no zombies) as (process id, start time). The start time
/// is "" when this user may not read it. A group that exists but shows no process counts as one
/// process with an unknown start time.
#[cfg(unix)]
pub fn group_members(pgid: u32) -> Vec<(u32, String)> {
    const ESRCH: i32 = 3;
    let gone = || unsafe { kill(-(pgid as i32), 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(ESRCH);
    if gone() {
        return vec![];
    }
    let all = procs::group(pgid);
    if all.is_empty() && !gone() {
        return vec![(pgid, String::new())];
    }
    all.into_iter().filter(|m| m.2).map(|m| (m.0, m.1)).collect()
}

/// The processes that started with an environment entry for which `f` is true, as far as this user may
/// read it. macOS hides the environment of its own programs, such as /bin/sh.
#[cfg(unix)]
pub fn find_by_env(f: &dyn Fn(&[u8]) -> bool) -> Vec<u32> {
    procs::all().into_iter().filter(|p| procs::environ(*p).split(|c| *c == 0).any(f)).collect()
}

#[cfg(unix)]
pub use procs::{boot_id, start_time};

/// /proc.
#[cfg(all(unix, not(target_os = "macos")))]
mod procs {
    pub fn boot_id() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default().trim().to_string()
    }

    /// (state, group, start time in clock ticks since boot)
    fn stat(pid: &str) -> Option<(String, String, String)> {
        let b = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let s = String::from_utf8_lossy(&b);
        let f: Vec<&str> = s[s.rfind(')')? + 1..].split_whitespace().collect(); // the name before it can hold anything
        Some((f.first()?.to_string(), f.get(2)?.to_string(), f.get(19)?.to_string()))
    }

    pub fn start_time(pid: u32) -> String {
        stat(&pid.to_string()).map(|s| s.2).unwrap_or_default()
    }

    /// A process whose first thread has ended looks like a zombie while its other threads still run.
    fn alive(pid: &str, state: &str) -> bool {
        let ended = |s: &str| matches!(s, "Z" | "X");
        !ended(state) || std::fs::read_dir(format!("/proc/{pid}/task")).is_ok_and(|d| {
            d.flatten().any(|t| stat(&format!("{pid}/task/{}", t.file_name().to_string_lossy())).is_some_and(|s| !ended(&s.0)))
        })
    }

    pub fn all() -> Vec<u32> {
        let Ok(dir) = std::fs::read_dir("/proc") else { return vec![] };
        dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect()
    }

    /// (process id, start time, still runs)
    pub fn group(pgid: u32) -> Vec<(u32, String, bool)> {
        let want = pgid.to_string();
        all().into_iter().filter_map(|pid| {
            let name = pid.to_string();
            let (state, group, start) = stat(&name)?;
            (group == want).then(|| (pid, start, alive(&name, &state)))
        }).collect()
    }

    pub fn environ(pid: u32) -> Vec<u8> {
        std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default()
    }
}

/// libproc and sysctl.
#[cfg(target_os = "macos")]
mod procs {
    use std::ffi::c_void;

    extern "C" {
        fn proc_listpids(kind: u32, info: u32, buf: *mut c_void, size: i32) -> i32;
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buf: *mut c_void, size: i32) -> i32;
        fn sysctl(name: *mut i32, n: u32, old: *mut c_void, old_len: *mut usize, new: *mut c_void, new_len: usize) -> i32;
        fn sysctlbyname(name: *const u8, old: *mut c_void, old_len: *mut usize, new: *mut c_void, new_len: usize) -> i32;
    }
    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_PIDTBSDINFO: i32 = 3;
    const CTL_KERN: i32 = 1;
    const KERN_ARGMAX: i32 = 8;
    const KERN_PROCARGS2: i32 = 49;
    const ESRCH: i32 = 3;

    pub fn boot_id() -> String {
        let mut b = [0u8; 64];
        let mut n = b.len();
        let rc = unsafe { sysctlbyname(b"kern.bootsessionuuid\0".as_ptr(), b.as_mut_ptr().cast(), &mut n, std::ptr::null_mut(), 0) };
        if rc != 0 {
            return String::new();
        }
        String::from_utf8_lossy(&b[..n]).trim_end_matches('\0').to_string()
    }

    /// Start time in microseconds. Err: the error number (ESRCH also for a zombie).
    fn start(pid: u32) -> Result<String, i32> {
        let mut b = [0u64; 17]; // struct proc_bsdinfo, 136 bytes; pbi_start_tvsec and _tvusec are the last 16
        let size = std::mem::size_of_val(&b) as i32;
        if unsafe { proc_pidinfo(pid as i32, PROC_PIDTBSDINFO, 0, b.as_mut_ptr().cast(), size) } != size {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok((b[15] * 1_000_000 + b[16]).to_string())
    }

    pub fn start_time(pid: u32) -> String {
        start(pid).unwrap_or_default()
    }

    /// Empty also when it fails.
    fn list(kind: u32, info: u32) -> Vec<u32> {
        let mut pids = vec![0i32; 4096];
        loop {
            let size = (pids.len() * 4) as i32;
            let got = unsafe { proc_listpids(kind, info, pids.as_mut_ptr().cast(), size) };
            if got < size {
                pids.truncate(got.max(0) as usize / 4);
                return pids.into_iter().filter(|p| *p > 0).map(|p| p as u32).collect();
            }
            pids.resize(pids.len() * 2, 0);
        }
    }

    pub fn all() -> Vec<u32> {
        list(PROC_ALL_PIDS, 0)
    }

    /// (process id, start time, still runs)
    pub fn group(pgid: u32) -> Vec<(u32, String, bool)> {
        list(PROC_PGRP_ONLY, pgid).into_iter().map(|p| match start(p) {
            Ok(s) => (p, s, true),
            Err(e) => (p, String::new(), e != ESRCH),
        }).collect()
    }

    pub fn environ(pid: u32) -> Vec<u8> {
        unsafe {
            let mut max = 0i32;
            let mut n = std::mem::size_of::<i32>();
            if sysctl([CTL_KERN, KERN_ARGMAX].as_mut_ptr(), 2, (&mut max as *mut i32).cast(), &mut n, std::ptr::null_mut(), 0) != 0 {
                return vec![];
            }
            let mut b = vec![0u8; max.max(0) as usize];
            let mut n = b.len();
            if sysctl([CTL_KERN, KERN_PROCARGS2, pid as i32].as_mut_ptr(), 3, b.as_mut_ptr().cast(), &mut n, std::ptr::null_mut(), 0) != 0 {
                return vec![];
            }
            b.truncate(n);
            after_args(&b).unwrap_or_default().to_vec()
        }
    }

    /// The layout is: number of arguments, program path, zeros, arguments, environment.
    fn after_args(b: &[u8]) -> Option<&[u8]> {
        let argc = i32::from_ne_bytes(b.get(..4)?.try_into().ok()?);
        let mut at = 4 + b[4..].iter().position(|c| *c == 0)?;
        at += b[at..].iter().position(|c| *c != 0)?;
        for _ in 0..argc {
            at += b[at..].iter().position(|c| *c == 0)? + 1;
        }
        b.get(at..)
    }
}

#[cfg(unix)]
pub fn is_root() -> bool {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() == 0 }
}

#[cfg(not(unix))]
pub fn is_root() -> bool {
    false
}

pub fn file_exists(p: &Path) -> bool {
    p.is_file()
}
