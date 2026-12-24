//! Cross-platform exclusive, non-blocking file lock held for a process lifetime (byte 0 locked with LockFileEx on Windows, flock on POSIX; the file holds the
//! holder's pid). The OS releases it when the process dies, so a crashed runner leaves no stale lock.
use crate::err::{Error, R};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub struct FileLock {
    path: PathBuf,
    f: Option<File>,
}

impl FileLock {
    pub fn acquire(path: &Path) -> R<FileLock> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        if !crate::sys::try_lock(&f) {
            return Err(Error::LockHeld(format!("{} is held by another runner", path.display())));
        }
        let _ = f.set_len(0);
        let _ = f.seek(SeekFrom::Start(0));
        let _ = f.write_all(std::process::id().to_string().as_bytes());
        Ok(FileLock { path: path.to_path_buf(), f: Some(f) })
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(f) = self.f.take() {
            crate::sys::unlock(&f);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn second_lock_is_refused_and_released_on_drop() {
        let d = std::env::temp_dir().join(format!("flowrun-lock-{}", crate::pyfmt::rand_u64()));
        let p = d.join("x.lock");
        let a = super::FileLock::acquire(&p).unwrap();
        assert!(matches!(super::FileLock::acquire(&p), Err(crate::err::Error::LockHeld(_))));
        drop(a);
        let _b = super::FileLock::acquire(&p).unwrap();
        let _ = std::fs::remove_dir_all(d);
    }
}
