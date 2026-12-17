use crate::{
    error::{Error, Result},
    settings::private_directory,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Persistent owner records intentionally share the original worker.lock SQLite format.
pub struct WorkerLock {
    file: PathBuf,
    token: String,
    connection: Option<Connection>,
}

impl WorkerLock {
    pub fn new(file: impl AsRef<Path>) -> Self {
        Self {
            file: file.as_ref().into(),
            token: Uuid::new_v4().to_string(),
            connection: None,
        }
    }

    pub fn acquire(&mut self) -> Result<()> {
        if self.connection.is_some() {
            return Ok(());
        }
        private_directory(
            self.file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let db = Connection::open(&self.file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.file, std::fs::Permissions::from_mode(0o600))?;
        }
        let acquired = (|| -> Result<()> {
            db.execute_batch("PRAGMA busy_timeout=5000; CREATE TABLE IF NOT EXISTS owner(id INTEGER PRIMARY KEY CHECK(id=1),pid INTEGER NOT NULL,token TEXT NOT NULL); BEGIN IMMEDIATE;")?;
            let owner = db
                .query_row("SELECT pid FROM owner WHERE id=1", [], |row| {
                    row.get::<_, i64>(0)
                })
                .optional()?;
            if let Some(pid) = owner.filter(|pid| process_alive(*pid)) {
                return Err(Error::new(
                    "LOCKED",
                    format!(
                        "A MusicDL worker is already running (PID {pid}). Use musicdl queue to inspect it."
                    ),
                ));
            }
            db.execute(
                "INSERT OR REPLACE INTO owner(id,pid,token) VALUES(1,?,?)",
                params![std::process::id(), self.token],
            )?;
            db.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(error) = acquired {
            let _ = db.execute_batch("ROLLBACK");
            return Err(error);
        }
        self.connection = Some(db);
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        let Some(db) = self.connection.take() else {
            return Ok(());
        };
        let result = db
            .execute("DELETE FROM owner WHERE id=1 AND token=?", [&self.token])
            .map(|_| ())
            .map_err(Error::from);
        db.close().map_err(|(_, error)| Error::from(error))?;
        result
    }
}

impl Drop for WorkerLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[cfg(unix)]
fn process_alive(pid: i64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: kill with signal zero only checks existence/permissions; it sends no signal.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn process_alive(pid: i64) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let Ok(pid) = u32::try_from(pid) else {
        return true;
    };
    // SAFETY: request a read-only process query handle for the stored PID; no pointers are supplied.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: GetLastError has no arguments and reads this thread's most recent API error.
        return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
    }
    let mut exit_code = 0_u32;
    // SAFETY: handle is valid and the output points to a live u32 for the duration of the call.
    let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    // SAFETY: this handle was returned by OpenProcess and is closed exactly once here.
    unsafe {
        CloseHandle(handle);
    }
    queried == 0 || exit_code == STILL_ACTIVE as u32
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_pid: i64) -> bool {
    true
}
