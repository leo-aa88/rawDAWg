//! Advisory single-writer project lock (`recovery/lock.json`): pid, host and time. A
//! second opener sees the holder and opens read-only unless it takes the lock over; a
//! stale lock (dead or reused pid on this host, written before the last boot, or older than
//! `STALE_AFTER`) is reclaimed. Taking, taking over and letting go follow one protocol: the
//! lock file stays in place, and its owner record is read and changed only through a handle
//! holding an exclusive OS lock on it (`ProjectLock::write_hooked`, `ProjectLock`'s drop); an
//! emptied record is a free project.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LOCK_FILE: &str = "recovery/lock.json";
pub const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    pub pid: u32,
    pub host: String,
    pub acquired_unix_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("project is open elsewhere (pid {} on {} since {} ms)", .0.pid, .0.host, .0.acquired_unix_ms)]
    Held(LockInfo),
    #[error("could not write the lock: {0}")]
    Io(String),
}

/// A project's lock, held by this process: let go when dropped (see `ProjectLock::write_hooked`
/// for the protocol both follow).
pub struct ProjectLock {
    path: PathBuf,
    pub info: LockInfo,
}

pub(crate) fn hostname() -> String {
    std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "local".into())
}

pub(crate) fn now_ms() -> u64 {
    #[cfg(test)]
    if let Some(ms) = FIXED_NOW.with(std::cell::Cell::get) {
        return ms;
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
thread_local! {
    /// A clock that stands still on this test thread (two locks taken "in the same millisecond").
    static FIXED_NOW: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// How far process start and boot times may lag a lock's own time stamp (coarse clocks, small
/// wall-clock adjustments) before a pid counts as reused.
const CLOCK_MARGIN_MS: u64 = 30_000;

/// Whether `info` still plausibly guards a live process.
pub fn is_live(info: &LockInfo) -> bool {
    let age = now_ms().saturating_sub(info.acquired_unix_ms);
    if age > STALE_AFTER.as_millis() as u64 {
        return false;
    }
    if info.host != hostname() {
        return true; // another machine: nothing to check here, the age rule decides
    }
    if info.pid == std::process::id() {
        return false; // our own earlier lock (crash in this process id is not possible)
    }
    // written before this machine last started: whatever runs under that pid now is another process
    if boot_unix_ms().is_some_and(|boot| info.acquired_unix_ms.saturating_add(CLOCK_MARGIN_MS) < boot) {
        return false;
    }
    match process_start_unix_ms(info.pid) {
        ProcessState::Gone => false,
        // started after the lock was written: the pid was reused by another program
        ProcessState::StartedAt(ms) => ms <= info.acquired_unix_ms.saturating_add(CLOCK_MARGIN_MS),
        ProcessState::Unknown => true, // running, start unknown (or not ours to query): the safe side
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
enum ProcessState {
    Gone,
    StartedAt(u64),
    Unknown,
}

/// When this machine started (unix ms), where the OS tells.
#[cfg(target_os = "linux")]
fn boot_unix_ms() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let secs: u64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
    Some(secs * 1000)
}

/// Linux: `/proc/<pid>/stat` field 22 is the start time in clock ticks after boot (USER_HZ,
/// 100 on every architecture rawDAWg targets).
#[cfg(target_os = "linux")]
fn process_start_unix_ms(pid: u32) -> ProcessState {
    const USER_HZ: u64 = 100;
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return if Path::new(&format!("/proc/{pid}")).exists() { ProcessState::Unknown } else { ProcessState::Gone };
    };
    // the command name (field 2) is in parentheses and may hold spaces: count after the last ')'
    let ticks = stat.rfind(')').and_then(|i| stat[i + 1..].split_whitespace().nth(22 - 3)).and_then(|t| t.parse::<u64>().ok());
    match (ticks, boot_unix_ms()) {
        (Some(t), Some(boot)) => ProcessState::StartedAt(boot + t * 1000 / USER_HZ),
        _ => ProcessState::Unknown,
    }
}

#[cfg(target_os = "windows")]
fn boot_unix_ms() -> Option<u64> {
    // SAFETY: GetTickCount64 takes no arguments and only reads the system tick count.
    let up = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    now_ms().checked_sub(up)
}

/// Windows: whether `pid` still runs and when it was created. A process we may not query counts
/// as running: the safe side for a lock.
#[cfg(target_os = "windows")]
fn process_start_unix_ms(pid: u32) -> ProcessState {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, FILETIME, GetLastError, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: OpenProcess takes plain values and returns a process handle or null; a non-null
    // handle is only passed to GetExitCodeProcess and GetProcessTimes (which write into locals we
    // own and outlive the calls) and then closed exactly once before returning. GetLastError reads
    // this thread's error code.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return if GetLastError() == ERROR_ACCESS_DENIED { ProcessState::Unknown } else { ProcessState::Gone };
        }
        let mut code = 0u32;
        let exited = GetExitCodeProcess(handle, &mut code) != 0 && code != STILL_ACTIVE as u32;
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
        let timed = GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        if exited {
            return ProcessState::Gone;
        }
        // FILETIME: 100 ns intervals since 1601-01-01
        let since_1601 = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        match since_1601.checked_sub(116_444_736_000_000_000) {
            Some(t) if timed => ProcessState::StartedAt(t / 10_000),
            _ => ProcessState::Unknown,
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn boot_unix_ms() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn process_start_unix_ms(_pid: u32) -> ProcessState {
    ProcessState::Unknown
}

impl ProjectLock {
    pub fn read(dir: &Path) -> Option<LockInfo> {
        let bytes = std::fs::read(dir.join(LOCK_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Take the lock of the project in `dir`; `force` takes over a live holder (the user's
    /// explicit choice). Only of a project that is there: it is checked before anything is
    /// written, and nothing is made outside it, so a project folder that is gone (moved aside by
    /// a replace, renamed, deleted) is never made again at its name. Writing inside the project
    /// is all it needs (nothing is made beside it).
    pub fn acquire(dir: &Path, force: bool) -> Result<Self, LockError> {
        if !dir.join(crate::persist::PROJECT_FILE).is_file() {
            return Err(LockError::Io(format!("{} is not a project folder (any more)", dir.display())));
        }
        Self::write(dir, force)
    }

    /// Take the lock of a per-user working folder (a never-saved project's), made if missing.
    /// Not for a folder the user chose: those are projects, locked with `acquire`.
    pub fn acquire_working(dir: &Path, force: bool) -> Result<Self, LockError> {
        std::fs::create_dir_all(dir).map_err(|e| LockError::Io(e.to_string()))?;
        Self::write(dir, force)
    }

    fn write(dir: &Path, force: bool) -> Result<Self, LockError> {
        Self::write_hooked(dir, force, LOCK_WAIT, &|| {}, &|| Ok(()))
    }

    /// `write` waiting at most `wait` for the lock file, with test hooks: one run once the lock
    /// was read and judged, before it is written, and one run once the new record is written
    /// (before it is synced), whose error counts as a failed write.
    ///
    /// One protocol for taking and letting go of a lock (see `ProjectLock`'s drop): the lock file stays
    /// where it is (made if missing, only inside the project that is there; never removed, so all
    /// openers meet at one file), and its owner record is only read and changed through a handle
    /// holding an exclusive OS lock on it (`File::lock`), so no acquisition or release writes
    /// between another's check and its write. If the OS lock cannot be had (another rawDAWg keeps
    /// it past `wait`, or the drive has no file locks) nothing is written and the lock is not
    /// taken: the project opens read-only. After writing, the file at the project's path must be
    /// the one written (the folder may have been moved between opening and locking): otherwise
    /// that record is taken back through the same handle and it is tried again.
    ///
    /// A failure after the record was changed (the write, the sync) puts the previous record back
    /// while the OS lock is still held, so a failed acquisition leaves no owner naming this
    /// process and never loses the owner it was taking over from.
    pub(crate) fn write_hooked(dir: &Path, force: bool, wait: Duration, after_check: &dyn Fn(), after_write: &dyn Fn() -> std::io::Result<()>) -> Result<Self, LockError> {
        use std::io::Read;
        let io = |e: std::io::Error| LockError::Io(format!("{}: {e}", dir.display()));
        let path = dir.join(LOCK_FILE);
        for _ in 0..5 {
            crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(io)?;
            let mut f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(io)?;
            lock_within(&f, wait).map_err(|e| {
                LockError::Io(if e.kind() == std::io::ErrorKind::WouldBlock {
                    format!("{}: another rawDAWg is opening or closing it; try again in a moment", dir.display())
                } else {
                    format!("{}: its lock file cannot be locked ({e}); it opens read-only", dir.display())
                })
            })?;
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).map_err(io)?;
            let existing = serde_json::from_slice::<LockInfo>(&bytes).ok();
            if let Some(existing) = &existing
                && is_live(existing)
                && !force
            {
                return Err(LockError::Held(existing.clone()));
            }
            after_check();
            let mut info = LockInfo { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() };
            // never the same record as the one it replaces (a take-over by this process within the
            // same millisecond): a release checks the record to know whether it is still its own
            if let Some(existing) = existing.filter(|e| e.pid == info.pid && e.host == info.host && e.acquired_unix_ms >= info.acquired_unix_ms) {
                info.acquired_unix_ms = existing.acquired_unix_ms + 1;
            }
            let json = serde_json::to_vec_pretty(&info).map_err(|e| LockError::Io(e.to_string()))?;
            if let Err(e) = put(&mut f, &json, after_write) {
                let _ = put(&mut f, &bytes, &|| Ok(()));
                return Err(io(e));
            }
            // the file at the project's path is the one written (still under our OS lock)
            if std::fs::File::open(&path).is_ok_and(|here| same_file(&f, &here)) {
                return Ok(Self { path, info });
            }
            // written where the folder went: the record that was there is put back, through the
            // same handle
            let _ = put(&mut f, &bytes, &|| Ok(()));
        }
        Err(LockError::Io(format!("{}: the lock could not be taken (the folder kept changing)", dir.display())))
    }
}

/// How long taking or letting go of a project's lock waits for another rawDAWg doing the same
/// (both take a moment: a read and a write of a small file).
pub const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Replace the whole content of the (locked) lock file with `record`, on disk.
fn put(f: &mut std::fs::File, record: &[u8], after_write: &dyn Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    use std::io::{Seek, Write};
    f.set_len(0)?;
    f.rewind()?;
    f.write_all(record)?;
    after_write()?;
    f.sync_all()
}

/// Take the OS lock on `f`, waiting at most `wait`; `ErrorKind::WouldBlock` past it.
fn lock_within(f: &std::fs::File, wait: Duration) -> std::io::Result<()> {
    let until = std::time::Instant::now() + wait;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
            Err(std::fs::TryLockError::WouldBlock) => return Err(std::io::ErrorKind::WouldBlock.into()),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Whether two open handles are the same file (not only the same path).
#[cfg(unix)]
fn same_file(a: &std::fs::File, b: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (a.metadata(), b.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Whether two open handles are the same file (not only the same path).
#[cfg(windows)]
fn same_file(a: &std::fs::File, b: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let id = |f: &std::fs::File| {
        // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of this plain C struct.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is an open file handle owned by `f`, valid for the call; `info` is a
        // properly aligned, writable struct the call fills in.
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) };
        (ok != 0).then_some((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
    };
    matches!((id(a), id(b)), (Some(x), Some(y)) if x == y)
}

/// Whether two open handles are the same file (not only the same path).
#[cfg(not(any(unix, windows)))]
fn same_file(_: &std::fs::File, _: &std::fs::File) -> bool {
    true
}

impl ProjectLock {
    /// Take the lock of a folder nobody holds, atomically: the lock file is created only if none
    /// is there (a fresh Save As target has none; a writer that got there first does). Unlike
    /// `acquire`, a stale lock is not taken over.
    pub fn reserve(dir: &Path) -> Result<Self, LockError> {
        use std::io::Write;
        let path = dir.join(LOCK_FILE);
        crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(|e| LockError::Io(format!("{}: {e}", dir.display())))?;
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(LockError::Held(Self::read(dir).unwrap_or(LockInfo { pid: 0, host: "another rawDAWg".into(), acquired_unix_ms: 0 })));
            }
            Err(e) => return Err(LockError::Io(e.to_string())),
        };
        let info = LockInfo { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() };
        let lock = Self { path, info };
        f.write_all(&serde_json::to_vec_pretty(&lock.info).map_err(|e| LockError::Io(e.to_string()))?).and_then(|()| f.sync_all()).map_err(|e| LockError::Io(e.to_string()))?;
        Ok(lock)
    }

    /// The locked folder was renamed to `dir` (with the lock file in it): this lock now guards it.
    pub(crate) fn moved_to(&mut self, dir: &Path) {
        self.path = dir.join(LOCK_FILE);
    }
}

impl Drop for ProjectLock {
    /// Letting go, by the same protocol as taking (see `ProjectLock::write_hooked`): under the OS
    /// lock, and only if the record is still this one (a take-over's successor keeps its own), the
    /// record is emptied; the file stays, so later openers still meet at it. If the OS lock cannot
    /// be had, the record is left (it reads as stale once this process ends).
    fn drop(&mut self) {
        use std::io::Read;
        let Ok(mut f) = std::fs::OpenOptions::new().read(true).write(true).open(&self.path) else { return };
        if lock_within(&f, LOCK_WAIT).is_err() {
            return;
        }
        let mut bytes = Vec::new();
        if f.read_to_end(&mut bytes).is_ok() && serde_json::from_slice::<LockInfo>(&bytes).ok().as_ref() == Some(&self.info) {
            let _ = f.set_len(0).and_then(|()| f.sync_all());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child process that runs until killed.
    fn sleeper() -> std::process::Child {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("ping");
            c.args(["-n", "60", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sleep");
            c.arg("60");
            c
        };
        cmd.stdout(std::process::Stdio::null()).spawn().expect("start a sleeping child process")
    }

    #[test]
    fn a_running_process_holds_the_lock_and_a_dead_or_reused_pid_does_not() {
        let mut child = sleeper();
        let lock = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        assert!(is_live(&lock), "a running process on this machine holds its lock");
        // the same pid stamped an hour before that process started: the pid was reused
        let reused = LockInfo { acquired_unix_ms: now_ms() - 3_600_000, ..lock.clone() };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        assert!(!is_live(&reused), "a process started after the lock is not its holder");
        // another machine's lock is honoured until it is stale
        assert!(is_live(&LockInfo { host: format!("{}-elsewhere", hostname()), ..reused.clone() }));
        let old = LockInfo { acquired_unix_ms: now_ms() - STALE_AFTER.as_millis() as u64 - 1000, ..lock.clone() };
        assert!(!is_live(&old), "older than STALE_AFTER");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!is_live(&lock), "the process is gone");
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_lock_written_before_the_machine_started_is_stale() {
        let boot = boot_unix_ms().expect("boot time");
        assert!(boot < now_ms() && boot > now_ms() - 400 * 86_400_000, "a plausible boot time: {boot}");
        let mut child = sleeper();
        // our running child's pid, but stamped before the boot: not the same process
        let lock = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: boot.saturating_sub(CLOCK_MARGIN_MS + 60_000) };
        assert!(!is_live(&lock));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_crashed_holder_leaves_a_lock_that_the_next_open_takes() {
        let dir = std::env::temp_dir().join(format!("rawdawg-lock-crash-{}", now_ms())).join("Song.rawdawg");
        std::fs::create_dir_all(dir.join("recovery")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        let mut child = sleeper();
        let info = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        std::fs::write(dir.join(LOCK_FILE), serde_json::to_vec(&info).unwrap()).unwrap();
        assert!(matches!(ProjectLock::acquire(&dir, false), Err(LockError::Held(_))), "held while that process runs");
        child.kill().unwrap();
        child.wait().unwrap();
        let taken = ProjectLock::acquire(&dir, false).expect("a dead holder's lock is reclaimed without asking");
        assert_eq!(ProjectLock::read(&dir), Some(taken.info.clone()));
        drop(taken);
        assert!(ProjectLock::read(&dir).is_none(), "released on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_over_in_the_same_millisecond_still_leaves_the_successor_its_claim() {
        let dir = std::env::temp_dir().join(format!("rawdawg-lock-same-ms-{}", std::process::id())).join("Song.rawdawg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("recovery")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        FIXED_NOW.with(|n| n.set(Some(now_ms())));
        let first = ProjectLock::acquire(&dir, false).unwrap();
        let next = ProjectLock::acquire(&dir, true).unwrap();
        FIXED_NOW.with(|n| n.set(None));
        assert_ne!(first.info, next.info, "a record never equals the one it replaces");
        drop(first);
        assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&next.info), "the successor keeps its claim");
        drop(next);
        assert!(ProjectLock::read(&dir).is_none());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
