//! Thin safe wrapper over the OS SQLite library, loaded at runtime (Windows: winsqlite3.dll from
//! System32; no C compiler is needed to build). Prepared statements are cached per connection.
#![allow(clippy::missing_safety_doc)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::Path;
use std::sync::OnceLock;

type Db = *mut c_void;
type St = *mut c_void;

#[allow(clippy::type_complexity)]
struct Api {
    open_v2: unsafe extern "C" fn(*const c_char, *mut Db, c_int, *const c_char) -> c_int,
    close_v2: unsafe extern "C" fn(Db) -> c_int,
    errmsg: unsafe extern "C" fn(Db) -> *const c_char,
    busy_timeout: unsafe extern "C" fn(Db, c_int) -> c_int,
    exec: unsafe extern "C" fn(Db, *const c_char, *mut c_void, *mut c_void, *mut *mut c_char) -> c_int,
    free: unsafe extern "C" fn(*mut c_void),
    prepare_v2: unsafe extern "C" fn(Db, *const c_char, c_int, *mut St, *mut *const c_char) -> c_int,
    step: unsafe extern "C" fn(St) -> c_int,
    reset: unsafe extern "C" fn(St) -> c_int,
    clear_bindings: unsafe extern "C" fn(St) -> c_int,
    finalize: unsafe extern "C" fn(St) -> c_int,
    bind_null: unsafe extern "C" fn(St, c_int) -> c_int,
    bind_int64: unsafe extern "C" fn(St, c_int, i64) -> c_int,
    bind_double: unsafe extern "C" fn(St, c_int, f64) -> c_int,
    bind_text: unsafe extern "C" fn(St, c_int, *const c_char, c_int, isize) -> c_int,
    column_count: unsafe extern "C" fn(St) -> c_int,
    column_type: unsafe extern "C" fn(St, c_int) -> c_int,
    column_int64: unsafe extern "C" fn(St, c_int) -> i64,
    column_double: unsafe extern "C" fn(St, c_int) -> f64,
    column_text: unsafe extern "C" fn(St, c_int) -> *const u8,
    column_bytes: unsafe extern "C" fn(St, c_int) -> c_int,
    changes: unsafe extern "C" fn(Db) -> c_int,
    get_autocommit: unsafe extern "C" fn(Db) -> c_int,
    #[allow(dead_code)]
    last_insert_rowid: unsafe extern "C" fn(Db) -> i64,
}

/// The library was not found: name it, with the command that installs it where we know the system.
fn missing() -> String {
    let lib = if cfg!(windows) { "winsqlite3.dll" } else if cfg!(target_os = "macos") { "libsqlite3.dylib" } else { "libsqlite3.so.0" };
    let os = if cfg!(target_os = "linux") { std::fs::read_to_string("/etc/os-release").unwrap_or_default() } else { String::new() };
    let how = install_command(&os, crate::sys::is_root()).map(|c| format!(". To install it: {c}")).unwrap_or_default();
    format!("cannot load the SQLite library {lib}{how}")
}

/// `os_release`: the text of /etc/os-release. Only Debian and what is based on it comes without the
/// library: the package managers of Fedora, RHEL, openSUSE and Arch need it themselves.
fn install_command(os_release: &str, root: bool) -> Option<String> {
    let of = |k: &str| os_release.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").replace(['"', '\''], "");
    let sudo = if root { "" } else { "sudo " };
    let debian = format!("{} {}", of("ID="), of("ID_LIKE=")).split_whitespace().any(|id| matches!(id, "debian" | "ubuntu"));
    debian.then(|| format!("{sudo}apt-get update && {sudo}apt-get install libsqlite3-0"))
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api() -> Result<&'static Api, String> {
    API.get_or_init(|| unsafe {
        let lib = crate::sys::Lib::open_sqlite().ok_or_else(missing)?;
        macro_rules! f {
            ($n:literal) => {{
                let p = lib.sym($n);
                if p.is_null() {
                    return Err(format!("sqlite symbol {} missing", $n));
                }
                std::mem::transmute::<*mut c_void, _>(p)
            }};
        }
        let a = Api {
            open_v2: f!("sqlite3_open_v2"),
            close_v2: f!("sqlite3_close_v2"),
            errmsg: f!("sqlite3_errmsg"),
            busy_timeout: f!("sqlite3_busy_timeout"),
            exec: f!("sqlite3_exec"),
            free: f!("sqlite3_free"),
            prepare_v2: f!("sqlite3_prepare_v2"),
            step: f!("sqlite3_step"),
            reset: f!("sqlite3_reset"),
            clear_bindings: f!("sqlite3_clear_bindings"),
            finalize: f!("sqlite3_finalize"),
            bind_null: f!("sqlite3_bind_null"),
            bind_int64: f!("sqlite3_bind_int64"),
            bind_double: f!("sqlite3_bind_double"),
            bind_text: f!("sqlite3_bind_text"),
            column_count: f!("sqlite3_column_count"),
            column_type: f!("sqlite3_column_type"),
            column_int64: f!("sqlite3_column_int64"),
            column_double: f!("sqlite3_column_double"),
            column_text: f!("sqlite3_column_text"),
            column_bytes: f!("sqlite3_column_bytes"),
            changes: f!("sqlite3_changes"),
            get_autocommit: f!("sqlite3_get_autocommit"),
            last_insert_rowid: f!("sqlite3_last_insert_rowid"),
        };
        std::mem::forget(lib); // loaded for the process lifetime
        Ok(a)
    })
    .as_ref()
    .map_err(|e| e.clone())
}

const OK: c_int = 0;
const ROW: c_int = 100;
const DONE: c_int = 101;
const TRANSIENT: isize = -1;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

impl Val {
    pub fn s(&self) -> String {
        match self {
            Val::Text(s) => s.clone(),
            Val::Null => String::new(),
            Val::Int(i) => i.to_string(),
            Val::Real(f) => crate::pyfmt::float_repr(*f),
        }
    }
    pub fn opt_s(&self) -> Option<String> {
        match self {
            Val::Null => None,
            v => Some(v.s()),
        }
    }
    pub fn i(&self) -> i64 {
        match self {
            Val::Int(i) => *i,
            Val::Real(f) => *f as i64,
            Val::Text(s) => s.trim().parse().unwrap_or(0),
            Val::Null => 0,
        }
    }
    pub fn opt_i(&self) -> Option<i64> {
        match self {
            Val::Null => None,
            v => Some(v.i()),
        }
    }
    pub fn f(&self) -> f64 {
        match self {
            Val::Int(i) => *i as f64,
            Val::Real(f) => *f,
            Val::Text(s) => s.trim().parse().unwrap_or(0.0),
            Val::Null => 0.0,
        }
    }
}

impl From<&str> for Val {
    fn from(s: &str) -> Val {
        Val::Text(s.to_string())
    }
}
impl From<String> for Val {
    fn from(s: String) -> Val {
        Val::Text(s)
    }
}
impl From<&String> for Val {
    fn from(s: &String) -> Val {
        Val::Text(s.clone())
    }
}
impl From<i64> for Val {
    fn from(i: i64) -> Val {
        Val::Int(i)
    }
}
impl From<f64> for Val {
    fn from(f: f64) -> Val {
        Val::Real(f)
    }
}
impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(o: Option<T>) -> Val {
        o.map(Into::into).unwrap_or(Val::Null)
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SqlError {
    pub code: i32,
    pub msg: String,
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

pub type Res<T> = Result<T, SqlError>;

pub struct Conn {
    db: Db,
    a: &'static Api,
    cache: RefCell<HashMap<String, St>>,
}

// A connection is only ever used by one thread at a time (it moves between threads through the
// pool), which SQLite allows in multi-thread mode.
unsafe impl Send for Conn {}

impl Conn {
    pub fn open(path: &Path) -> Res<Conn> {
        let a = api().map_err(|m| SqlError { code: -1, msg: m })?;
        let p = std::ffi::CString::new(path.to_string_lossy().as_bytes()).map_err(|_| SqlError { code: -1, msg: "bad path".into() })?;
        let mut db: Db = std::ptr::null_mut();
        // READWRITE | CREATE | NOMUTEX (one thread at a time per connection)
        let rc = unsafe { (a.open_v2)(p.as_ptr(), &mut db, 0x2 | 0x4 | 0x8000, std::ptr::null()) };
        let c = Conn { db, a, cache: RefCell::new(HashMap::new()) };
        if rc != OK {
            let e = c.err(rc);
            return Err(e);
        }
        unsafe {
            (a.busy_timeout)(db, 30_000);
        }
        Ok(c)
    }

    fn err(&self, code: c_int) -> SqlError {
        let msg = if self.db.is_null() {
            format!("sqlite error {code}")
        } else {
            unsafe { CStr::from_ptr((self.a.errmsg)(self.db)).to_string_lossy().into_owned() }
        };
        SqlError { code, msg }
    }

    /// Run one or more statements without results.
    pub fn exec(&self, sql: &str) -> Res<()> {
        let c = std::ffi::CString::new(sql).unwrap();
        let mut em: *mut c_char = std::ptr::null_mut();
        let rc = unsafe { (self.a.exec)(self.db, c.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), &mut em) };
        if rc != OK {
            let msg = if em.is_null() {
                self.err(rc).msg
            } else {
                let m = unsafe { CStr::from_ptr(em).to_string_lossy().into_owned() };
                unsafe { (self.a.free)(em as *mut c_void) };
                m
            };
            return Err(SqlError { code: rc, msg });
        }
        Ok(())
    }

    fn stmt(&self, sql: &str) -> Res<St> {
        if let Some(s) = self.cache.borrow().get(sql) {
            return Ok(*s);
        }
        let mut st: St = std::ptr::null_mut();
        let rc = unsafe {
            (self.a.prepare_v2)(self.db, sql.as_ptr() as *const c_char, sql.len() as c_int, &mut st, std::ptr::null_mut())
        };
        if rc != OK {
            return Err(self.err(rc));
        }
        self.cache.borrow_mut().insert(sql.to_string(), st);
        Ok(st)
    }

    fn bind(&self, st: St, args: &[Val]) -> Res<()> {
        for (i, v) in args.iter().enumerate() {
            let i = (i + 1) as c_int;
            let rc = unsafe {
                match v {
                    Val::Null => (self.a.bind_null)(st, i),
                    Val::Int(x) => (self.a.bind_int64)(st, i, *x),
                    Val::Real(x) => (self.a.bind_double)(st, i, *x),
                    Val::Text(s) => (self.a.bind_text)(st, i, s.as_ptr() as *const c_char, s.len() as c_int, TRANSIENT),
                }
            };
            if rc != OK {
                return Err(self.err(rc));
            }
        }
        Ok(())
    }

    fn finish(&self, st: St) {
        unsafe {
            (self.a.reset)(st);
            (self.a.clear_bindings)(st);
        }
    }

    /// Execute a statement; returns the number of changed rows.
    pub fn run(&self, sql: &str, args: &[Val]) -> Res<i64> {
        let st = self.stmt(sql)?;
        self.bind(st, args).inspect_err(|_| self.finish(st))?;
        loop {
            let rc = unsafe { (self.a.step)(st) };
            match rc {
                ROW => continue,
                DONE => break,
                _ => {
                    let e = self.err(rc);
                    self.finish(st);
                    return Err(e);
                }
            }
        }
        self.finish(st);
        Ok(unsafe { (self.a.changes)(self.db) } as i64)
    }

    pub fn query(&self, sql: &str, args: &[Val]) -> Res<Vec<Vec<Val>>> {
        let st = self.stmt(sql)?;
        self.bind(st, args).inspect_err(|_| self.finish(st))?;
        let mut out = Vec::new();
        loop {
            let rc = unsafe { (self.a.step)(st) };
            match rc {
                ROW => {
                    let n = unsafe { (self.a.column_count)(st) };
                    let mut row = Vec::with_capacity(n as usize);
                    for i in 0..n {
                        row.push(unsafe { self.col(st, i) });
                    }
                    out.push(row);
                }
                DONE => break,
                _ => {
                    let e = self.err(rc);
                    self.finish(st);
                    return Err(e);
                }
            }
        }
        self.finish(st);
        Ok(out)
    }

    unsafe fn col(&self, st: St, i: c_int) -> Val {
        match (self.a.column_type)(st, i) {
            1 => Val::Int((self.a.column_int64)(st, i)),
            2 => Val::Real((self.a.column_double)(st, i)),
            5 => Val::Null,
            _ => {
                let p = (self.a.column_text)(st, i);
                let n = (self.a.column_bytes)(st, i);
                if p.is_null() {
                    Val::Text(String::new())
                } else {
                    Val::Text(String::from_utf8_lossy(std::slice::from_raw_parts(p, n as usize)).into_owned())
                }
            }
        }
    }

    pub fn in_transaction(&self) -> bool {
        unsafe { (self.a.get_autocommit)(self.db) == 0 }
    }

    #[allow(dead_code)]
    pub fn last_insert_rowid(&self) -> i64 {
        unsafe { (self.a.last_insert_rowid)(self.db) }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        unsafe {
            for (_, s) in self.cache.borrow_mut().drain() {
                (self.a.finalize)(s);
            }
            (self.a.close_v2)(self.db);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_library_is_named_for_this_system_only() {
        let m = missing();
        for (lib, here) in [("winsqlite3.dll", cfg!(windows)), ("libsqlite3.dylib", cfg!(target_os = "macos")), ("libsqlite3.so.0", cfg!(target_os = "linux"))] {
            assert_eq!(m.contains(lib), here, "{m}");
        }
        assert!(cfg!(target_os = "linux") || !m.contains("install"), "{m}");
    }

    #[test]
    fn the_install_command_fits_the_distribution() {
        let apt = "sudo apt-get update && sudo apt-get install libsqlite3-0";
        for (os, want) in [
            ("PRETTY_NAME=\"Debian GNU/Linux 12\"\nVERSION_ID=\"12\"\nID=debian\n", Some(apt)),
            ("ID=ubuntu\nID_LIKE=debian\n", Some(apt)),
            ("ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n", Some(apt)),
            ("ID=\"rhel\"\nID_LIKE=\"fedora\"\n", None),
            ("ID=nixos\n", None),
            ("", None),
        ] {
            assert_eq!(install_command(os, false).as_deref(), want, "{os}");
        }
        assert_eq!(install_command("ID=debian", true).unwrap(), "apt-get update && apt-get install libsqlite3-0");
    }
}
