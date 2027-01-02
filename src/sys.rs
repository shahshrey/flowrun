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
