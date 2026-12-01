//! Advisory single-writer project lock (`recovery/lock.json`): pid, host and time. A
//! second opener sees the holder and opens read-only unless it takes the lock over; a
//! stale lock is reclaimed: on this host one whose process is gone, whose pid was reused or
//! that was written before the last boot (however old or young it is); from another host one
//! older than `STALE_AFTER`.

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
    path: PathBuf,
    pub info: LockInfo,
}

/// This machine's name as the lock records it, read from the system and not from a shell
/// variable: `HOSTNAME` is exported to some windows of a desktop session and not to others, and
/// a lock is judged by its process only when both name the machine alike (`is_live`). Read once.
pub fn hostname() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(target_os = "linux")]
        if let Ok(n) = std::fs::read_to_string("/proc/sys/kernel/hostname")
            && !n.trim().is_empty()
        {
            return n.trim().to_owned();
        }
        // (Windows sets COMPUTERNAME for every process)
        std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "unknown host".into())
    })
    .clone()
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_millis() as u64).unwrap_or(0)
}

/// How far process start and boot times may lag a lock's own time stamp (coarse clocks, small
/// wall-clock adjustments) before a pid counts as reused.
const CLOCK_MARGIN_MS: u64 = 30_000;

/// Whether `info` still plausibly guards a live process. On this machine the process itself
/// decides (whether it runs and started before the record), however old the record is: a
/// project open all day stays held. Another machine's record can only be judged by its age: it
/// counts as live until it is older than `STALE_AFTER`.
pub fn is_live(info: &LockInfo) -> bool {
    is_live_at(info, now_ms())
}

/// `is_live` at the time `now` (unix ms): only the record's age is measured against it; when
/// this machine and its processes started is always read from the system.
fn is_live_at(info: &LockInfo, now: u64) -> bool {
    let fresh = now.saturating_sub(info.acquired_unix_ms) <= STALE_AFTER.as_millis() as u64;
    if info.host != hostname() {
        return fresh; // another machine: nothing to check here, the age rule decides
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
        ProcessState::Unknown => fresh, // running, start unknown (or not ours to query): the age tells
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
        let path = dir.join(LOCK_FILE);
        if let Some(existing) = Self::read(dir)
            && is_live(&existing)
            && !force
        {
            return Err(LockError::Held(existing));
        }
        crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(|e| LockError::Io(format!("{}: {e}", dir.display())))?;
        let info = LockInfo { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() };
        std::fs::write(&path, serde_json::to_vec_pretty(&info).map_err(|e| LockError::Io(e.to_string()))?).map_err(|e| LockError::Io(e.to_string()))?;
        Ok(Self { path, info })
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
    fn drop(&mut self) {
        if Self::read(self.path.parent().and_then(|p| p.parent()).unwrap_or(Path::new("."))).as_ref() == Some(&self.info) {
            let _ = std::fs::remove_file(&self.path);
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
        let old = LockInfo { host: format!("{}-elsewhere", hostname()), acquired_unix_ms: now_ms() - STALE_AFTER.as_millis() as u64 - 1000, ..lock.clone() };
        assert!(!is_live(&old), "another machine's lock older than STALE_AFTER");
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

    #[cfg(target_os = "linux")]
    #[test]
    fn the_host_is_the_machine_name_not_a_shell_variable() {
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(hostname(), name.trim());
    }

    #[test]
    fn a_running_holder_on_this_machine_keeps_its_lock_however_old_its_record() {
        let mut child = sleeper();
        std::thread::sleep(Duration::from_millis(50));
        let record = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        // seven hours later (the session ran all day): only the record's age moves on, the
        // machine's and the process's start times are the real ones
        let later = record.acquired_unix_ms + 7 * 3_600_000;
        let here = is_live_at(&record, later);
        // another machine's record of that age is stale
        let elsewhere = is_live_at(&LockInfo { host: format!("{}-elsewhere", hostname()), ..record.clone() }, later);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(here, "this machine's running holder keeps it");
        assert!(!elsewhere);
        assert!(!is_live_at(&record, later), "and lets go once its process is gone");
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
