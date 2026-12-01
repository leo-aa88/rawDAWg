//! Advisory single-writer project lock (`recovery/lock.json`): pid, host and time. A
//! second opener sees the holder and opens read-only unless it takes the lock over; a
//! stale lock (dead or reused pid on this host, written before the last boot, or older than
//! `STALE_AFTER`) is reclaimed.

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

pub struct ProjectLock {
    pub info: LockInfo,
    /// The lock file, released when the last share of this lock is dropped (see `share`).
    held: std::sync::Arc<Held>,
}

/// Locks of this process that its own ordinary acquisitions must honour (see `ProjectLock::pin`).
static PINNED: std::sync::Mutex<Vec<LockInfo>> = std::sync::Mutex::new(Vec::new());

fn is_pinned(info: &LockInfo) -> bool {
    PINNED.lock().unwrap_or_else(|e| e.into_inner()).contains(info)
}

/// A share of a lock that counts as live for this process too while it is held: a step that must
/// decide about the locked project undisturbed (a trash step checking the copy a replace put in
/// place) holds one, so even this app's own Open or Save As cannot take the lock over meanwhile
/// (only an explicit take-over can).
pub struct Pinned {
    _lock: ProjectLock,
    info: LockInfo,
}

impl Drop for Pinned {
    fn drop(&mut self) {
        let mut pinned = PINNED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = pinned.iter().position(|p| *p == self.info) {
            pinned.remove(i);
        }
    }
}

/// A lock file this process wrote, removed (if still ours) when no share holds it any more.
struct Held {
    path: std::sync::Mutex<PathBuf>,
    info: LockInfo,
}

impl Held {
    fn new(path: PathBuf, info: LockInfo) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { path: std::sync::Mutex::new(path), info })
    }
}

pub(crate) fn hostname() -> String {
    std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "local".into())
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_millis() as u64).unwrap_or(0)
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
        // our own earlier lock (crash in this process id is not possible), unless a step of this
        // process holds it pinned (see `ProjectLock::pin`)
        return is_pinned(info);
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
        Self::write_hooked(dir, force, &|| {})
    }

    /// `write` with a test hook run once the lock was read and judged, before it is written.
    ///
    /// Checking and taking the lock are one step against every other rawDAWg doing the same: the
    /// lock file is opened (made if missing, only inside the project that is there) and held under
    /// an exclusive OS lock (`File::lock`) while it is read, judged and rewritten through that
    /// same handle, so no acquisition can write between another one's check and its write. Then
    /// the file at the project's path must hold what was written (the folder may have been moved
    /// between opening and locking: the write then went with it); otherwise it is tried again.
    pub(crate) fn write_hooked(dir: &Path, force: bool, after_check: &dyn Fn()) -> Result<Self, LockError> {
        use std::io::{Read, Seek, Write};
        let io = |e: std::io::Error| LockError::Io(format!("{}: {e}", dir.display()));
        let path = dir.join(LOCK_FILE);
        for _ in 0..5 {
            crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(io)?;
            let mut f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(io)?;
            // (a file system without locks: the check below is all there is)
            let _ = f.lock();
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).map_err(io)?;
            if let Ok(existing) = serde_json::from_slice::<LockInfo>(&bytes)
                && is_live(&existing)
                && !force
            {
                return Err(LockError::Held(existing));
            }
            after_check();
            let info = LockInfo { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() };
            let json = serde_json::to_vec_pretty(&info).map_err(|e| LockError::Io(e.to_string()))?;
            f.set_len(0).and_then(|()| f.rewind()).and_then(|()| f.write_all(&json)).and_then(|()| f.sync_all()).map_err(io)?;
            drop(f);
            if Self::read(dir).as_ref() == Some(&info) {
                return Ok(Self { held: Held::new(path, info.clone()), info });
            }
        }
        Err(LockError::Io(format!("{}: the lock could not be taken (the folder kept changing)", dir.display())))
    }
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
        let lock = Self { held: Held::new(path, info.clone()), info };
        f.write_all(&serde_json::to_vec_pretty(&lock.info).map_err(|e| LockError::Io(e.to_string()))?).and_then(|()| f.sync_all()).map_err(|e| LockError::Io(e.to_string()))?;
        Ok(lock)
    }

    /// The locked folder was renamed to `dir` (with the lock file in it): this lock (and every
    /// share of it) now guards it.
    pub(crate) fn moved_to(&mut self, dir: &Path) {
        *self.held.path.lock().unwrap_or_else(|e| e.into_inner()) = dir.join(LOCK_FILE);
    }

    /// Another handle on the same lock: the lock file stays until every share is dropped, so a
    /// worker can keep a project held (no other rawDAWg opens or replaces it) while the app may
    /// let its own handle go.
    pub(crate) fn share(&self) -> Self {
        Self { info: self.info.clone(), held: self.held.clone() }
    }

    /// A share that this process's own non-forced acquisitions also treat as live (`Pinned`).
    pub(crate) fn pin(&self) -> Pinned {
        PINNED.lock().unwrap_or_else(|e| e.into_inner()).push(self.info.clone());
        Pinned { _lock: self.share(), info: self.info.clone() }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let path = self.path.lock().unwrap_or_else(|e| e.into_inner());
        if ProjectLock::read(path.parent().and_then(|p| p.parent()).unwrap_or(Path::new("."))).as_ref() == Some(&self.info) {
            let _ = std::fs::remove_file(&*path);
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
}
