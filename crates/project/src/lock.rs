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

/// The owner record: who holds the project (absent or unreadable: nobody). Only ever replaced
/// whole, by a rename, so it is always the old record or the new one, never a partial one.
pub const LOCK_FILE: &str = "recovery/lock.json";
/// The file every opener takes an exclusive OS lock on while it reads or changes the owner
/// record. It is never replaced or removed, so all openers meet at one file.
pub const SYNC_FILE: &str = "recovery/lock.sync";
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
    /// The condition the acquisition was made under no longer held once the lock was read
    /// (`ProjectLock::acquire_if`): nothing was written.
    #[error("the project changed while it was being locked")]
    Changed,
}

/// A project's lock, held by this process: let go when dropped (see `ProjectLock::write_hooked`
/// for the protocol both follow).
pub struct ProjectLock {
    /// The project folder it guards (follows a rename, see `moved_to`).
    dir: PathBuf,
    pub info: LockInfo,
}

/// This machine's name, as the system has it (not a shell variable: `HOSTNAME` is usually not
/// exported to a desktop app, and two machines sharing a project drive must never both be
/// "local"). Read once.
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

/// How often a holder rewrites its record with a new time while it holds the lock
/// (`ProjectLock::refresh`), so another machine, which can only judge it by its age, never takes
/// a lock that is still held.
pub const REFRESH_EVERY: Duration = Duration::from_secs(30 * 60);

/// Whether `info` still plausibly guards a live process. On this machine the process itself
/// decides (whether it runs and started before the record), however old the record is; another
/// machine's record counts as live until it is older than `STALE_AFTER` (its holder refreshes it
/// every `REFRESH_EVERY` while it runs).
pub fn is_live(info: &LockInfo) -> bool {
    let fresh = now_ms().saturating_sub(info.acquired_unix_ms) <= STALE_AFTER.as_millis() as u64;
    if info.host != hostname() {
        return fresh; // another machine: only the age tells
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
        read_record(dir).ok().flatten()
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
        Self::write_hooked(dir, force, LOCK_WAIT, &|| true, &|| Ok(()))
    }

    /// `acquire`, taken only if `still` holds once the owner record was read under the sync lock
    /// (else `LockError::Changed` and nothing written): a take-over of a project only while it is
    /// still the one the session read, decided before anything is published, so nothing has to be
    /// undone and no owner is ever erased by a take-over that changed its mind.
    pub fn acquire_if(dir: &Path, force: bool, still: &dyn Fn() -> bool) -> Result<Self, LockError> {
        if !dir.join(crate::persist::PROJECT_FILE).is_file() {
            return Err(LockError::Io(format!("{} is not a project folder (any more)", dir.display())));
        }
        Self::write_hooked(dir, force, LOCK_WAIT, still, &|| Ok(()))
    }

    /// Rewrite this lock's record with a new time (by the same protocol), so it is not taken for
    /// stale by another machine; only while the record is still this one. Every
    /// `REFRESH_EVERY` while a project is held.
    pub fn refresh(&mut self) -> Result<(), LockError> {
        let io = |e: std::io::Error| LockError::Io(format!("{}: {e}", self.dir.display()));
        let Some(_sync) = lock_sync(&self.dir, LOCK_WAIT)? else {
            return Err(LockError::Io(format!("{}: the folder changed", self.dir.display())));
        };
        match read_record(&self.dir).map_err(io)? {
            Some(r) if r == self.info => {}
            Some(r) => return Err(LockError::Held(r)),
            None => return Err(LockError::Io(format!("{}: its lock record is gone", self.dir.display()))),
        }
        let mut info = LockInfo { acquired_unix_ms: now_ms(), ..self.info.clone() };
        if info.acquired_unix_ms <= self.info.acquired_unix_ms {
            info.acquired_unix_ms = self.info.acquired_unix_ms + 1;
        }
        publish(&self.dir, &info, &|| Ok(())).map_err(io)?;
        self.info = info;
        Ok(())
    }

    /// `write` waiting at most `wait` for the sync file, with hooks: one run once the owner record
    /// was read and judged, which may stop it (`false`: `LockError::Changed`, nothing written),
    /// and one run once the new record is on disk beside it (before it is published), whose error
    /// counts as a failed write (tests).
    ///
    /// One protocol for taking and letting go of a lock (see `ProjectLock`'s drop):
    /// - every opener first takes an exclusive OS lock (`File::lock`) on `SYNC_FILE`, made if
    ///   missing (only inside the project that is there) and never replaced or removed, and
    ///   checks that the file at the project's path is the one it locked (else the folder moved
    ///   meanwhile: it tries again);
    /// - under that lock it reads the owner record (`LOCK_FILE`) and judges it;
    /// - it publishes its own record by writing a new file beside it, putting it on disk and
    ///   renaming it over the record: an interruption at any point (a crash, a power cut, a
    ///   refused write) leaves the old record or the new one, whole, never an empty or partial
    ///   one, so an owner is never erased by a take-over that did not finish;
    /// - a release removes the record (only its own) under the same lock.
    ///
    /// If the OS lock cannot be had (another rawDAWg keeps it past `wait`, or the drive has no
    /// file locks), or the record cannot be read, nothing is written and the lock is not taken:
    /// the project opens read-only.
    pub(crate) fn write_hooked(
        dir: &Path,
        force: bool,
        wait: Duration,
        after_check: &dyn Fn() -> bool,
        before_publish: &dyn Fn() -> std::io::Result<()>,
    ) -> Result<Self, LockError> {
        let io = |e: std::io::Error| LockError::Io(format!("{}: {e}", dir.display()));
        for _ in 0..5 {
            let Some(sync) = lock_sync(dir, wait)? else { continue };
            // (abandoned new records of an interrupted acquisition: only ever written under this lock)
            clear_unpublished(dir);
            let existing = read_record(dir).map_err(io)?;
            if let Some(existing) = &existing
                && is_live(existing)
                && !force
            {
                return Err(LockError::Held(existing.clone()));
            }
            if !after_check() {
                return Err(LockError::Changed);
            }
            let mut info = LockInfo { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() };
            // never the same record as the one it replaces (a take-over by this process within the
            // same millisecond): a release checks the record to know whether it is still its own
            if let Some(existing) = existing.filter(|e| e.pid == info.pid && e.host == info.host && e.acquired_unix_ms >= info.acquired_unix_ms) {
                info.acquired_unix_ms = existing.acquired_unix_ms + 1;
            }
            publish(dir, &info, before_publish).map_err(io)?;
            // still the folder whose sync file is locked (it may have been moved after the check
            // where folders can move with files open in them): else the record went into another
            // folder at that name; it is taken back there and it is tried again
            if std::fs::File::open(dir.join(SYNC_FILE)).is_ok_and(|here| same_file(&sync, &here)) {
                return Ok(Self { dir: dir.to_path_buf(), info });
            }
            if read_record(dir).ok().flatten().as_ref() == Some(&info) {
                let _ = std::fs::remove_file(dir.join(LOCK_FILE));
            }
        }
        Err(LockError::Io(format!("{}: the lock could not be taken (the folder kept changing)", dir.display())))
    }
}

/// The owner record in `dir`: `None` when there is none (or it does not read as one: nobody
/// holds it); an error when it cannot be read at all (then nothing may be decided from it).
fn read_record(dir: &Path) -> std::io::Result<Option<LockInfo>> {
    match std::fs::read(dir.join(LOCK_FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Take the OS lock on `dir`'s sync file (made if missing, only inside the project that is
/// there), within `wait`, and check that the file at the project's path is the one locked.
/// `None`: it is not (the folder was moved or replaced meanwhile); try again.
fn lock_sync(dir: &Path, wait: Duration) -> Result<Option<std::fs::File>, LockError> {
    let io = |e: std::io::Error| LockError::Io(format!("{}: {e}", dir.display()));
    crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(io)?;
    let path = dir.join(SYNC_FILE);
    let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(io)?;
    lock_within(&f, wait).map_err(|e| {
        LockError::Io(if e.kind() == std::io::ErrorKind::WouldBlock {
            format!("{}: another rawDAWg is opening or closing it; try again in a moment", dir.display())
        } else {
            format!("{}: its lock cannot be taken ({e}); it opens read-only", dir.display())
        })
    })?;
    Ok(std::fs::File::open(&path).is_ok_and(|here| same_file(&f, &here)).then_some(f))
}

/// The prefix of a new owner record being written beside the record (published by a rename).
const UNPUBLISHED: &str = "lock.json.new-";

fn clear_unpublished(dir: &Path) {
    for e in std::fs::read_dir(dir.join(crate::persist::RECOVERY_DIR)).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(UNPUBLISHED) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Publish `info` as the owner record of `dir` (under the sync lock): written beside it, put on
/// disk, then renamed over it in one step. On failure the new file is removed and the record is
/// as it was.
fn publish(dir: &Path, info: &LockInfo, before_publish: &dyn Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    use std::io::Write;
    let new = dir.join(crate::persist::RECOVERY_DIR).join(format!("{UNPUBLISHED}{}-{}", std::process::id(), info.acquired_unix_ms));
    let written = (|| {
        let mut f = std::fs::File::create(&new)?;
        f.write_all(&serde_json::to_vec_pretty(info).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
        before_publish()?;
        rename_over(&new, &dir.join(LOCK_FILE))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    sync_folder(&dir.join(crate::persist::RECOVERY_DIR));
    written
}

/// Rename `from` over `to` (replacing it in one step). Windows refuses while another program has
/// `to` open without sharing deletion (a virus scanner, an indexer): tried again for a moment.
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Remove `path`, tried again for a moment where Windows refuses while another program has it open
/// without sharing deletion.
fn remove_retrying(path: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::remove_file(path) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Hold the sync lock of `dir` (as an acquisition does) while a replace moves that folder aside
/// and the new copy in, so no acquisition is half-way through in a folder that is moving
/// (where folders can move with files open in them; on Windows the open file would refuse the
/// move). `None`: it could not be had in time.
#[cfg(unix)]
pub(crate) fn hold_sync(dir: &Path) -> Option<std::fs::File> {
    lock_sync(dir, LOCK_WAIT).ok().flatten()
}

fn sync_folder(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// How long taking or letting go of a project's lock waits for another rawDAWg doing the same
/// (both take a moment: a read and a write of a small file).
pub const LOCK_WAIT: Duration = Duration::from_secs(2);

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
    /// Take the lock of a folder nobody holds (a fresh Save As staging folder this process just
    /// made): like `acquire`, but a record already there (any, also a stale one) refuses it.
    pub fn reserve(dir: &Path) -> Result<Self, LockError> {
        let io = |e: std::io::Error| LockError::Io(format!("{}: {e}", dir.display()));
        let Some(_sync) = lock_sync(dir, LOCK_WAIT)? else {
            return Err(LockError::Io(format!("{}: the folder changed while it was reserved", dir.display())));
        };
        if let Some(existing) = read_record(dir).map_err(io)? {
            return Err(LockError::Held(existing));
        }
        if dir.join(LOCK_FILE).exists() {
            return Err(LockError::Held(LockInfo { pid: 0, host: "another rawDAWg".into(), acquired_unix_ms: 0 }));
        }
        let info = LockInfo { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() };
        publish(dir, &info, &|| Ok(())).map_err(io)?;
        Ok(Self { dir: dir.to_path_buf(), info })
    }

    /// The locked folder was renamed to `dir` (with the lock file in it): this lock now guards it.
    pub(crate) fn moved_to(&mut self, dir: &Path) {
        self.dir = dir.to_path_buf();
    }
}

impl Drop for ProjectLock {
    /// Letting go, by the same protocol as taking (see `ProjectLock::write_hooked`): under the
    /// sync lock, and only if the record is still this one (a take-over's successor keeps its
    /// own), the record is removed in one step; the sync file stays. If the lock cannot be had,
    /// the record is left (it reads as stale once this process ends).
    fn drop(&mut self) {
        let Ok(Some(_sync)) = lock_sync(&self.dir, LOCK_WAIT) else { return };
        if read_record(&self.dir).ok().flatten().as_ref() == Some(&self.info) {
            let _ = remove_retrying(&self.dir.join(LOCK_FILE));
            sync_folder(&self.dir.join(crate::persist::RECOVERY_DIR));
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

    /// The child side of `a_take_over_cut_short_by_a_crash_leaves_the_old_owner_whole`: a
    /// take-over whose process exits just before it publishes (only when the parent asks for it).
    #[test]
    fn child_take_over_that_crashes() {
        let Ok(dir) = std::env::var("RAWDAWG_LOCK_CRASH_DIR") else { return };
        let _ = ProjectLock::write_hooked(Path::new(&dir), true, LOCK_WAIT, &|| true, &|| std::process::exit(7));
    }

    #[test]
    fn a_take_over_cut_short_by_a_crash_leaves_the_old_owner_whole() {
        let dir = std::env::temp_dir().join(format!("rawdawg-lock-crash-mid-{}", std::process::id())).join("Song.rawdawg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("recovery")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        // another rawDAWg holds and edits it
        let mut holder = sleeper();
        let theirs = LockInfo { pid: holder.id(), host: hostname(), acquired_unix_ms: now_ms() };
        std::fs::write(dir.join(LOCK_FILE), serde_json::to_vec(&theirs).unwrap()).unwrap();
        let before = std::fs::read(dir.join(LOCK_FILE)).unwrap();
        // a third one takes it over and its process ends in the middle (a crash, a power cut)
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock::tests::child_take_over_that_crashes", "--nocapture", "--test-threads=1"])
            .env("RAWDAWG_LOCK_CRASH_DIR", &dir)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(7), "the take-over was cut short before it published");
        let after = std::fs::read(dir.join(LOCK_FILE));
        let held = ProjectLock::acquire(&dir, false);
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert_eq!(after.ok(), Some(before), "the owner record is the old one, whole");
        assert!(matches!(held, Err(LockError::Held(ref h)) if *h == theirs), "and still keeps others out: {:?}", held.as_ref().err());
        // once that owner has ended, the next acquisition takes it and clears the unfinished record
        let lock = ProjectLock::acquire(&dir, false).unwrap();
        let unfinished = std::fs::read_dir(dir.join("recovery")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(UNPUBLISHED)).count();
        assert_eq!(unfinished, 0);
        drop(lock);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_running_holder_on_this_machine_keeps_its_lock_however_old_its_record() {
        let mut child = sleeper();
        std::thread::sleep(Duration::from_millis(50));
        let record = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        // seven hours later (the session ran all day, its record never rewritten)
        FIXED_NOW.with(|n| n.set(Some(record.acquired_unix_ms + 7 * 3_600_000)));
        let here = is_live(&record);
        // another machine's record of that age is stale (it would have been refreshed)
        let elsewhere = is_live(&LockInfo { host: format!("{}-elsewhere", hostname()), ..record.clone() });
        FIXED_NOW.with(|n| n.set(None));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(here, "this machine's running holder keeps it");
        assert!(!elsewhere);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_host_is_the_machine_name_not_a_shell_variable() {
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(hostname(), name.trim());
    }

    #[test]
    fn a_held_lock_is_refreshed_and_one_taken_over_is_not() {
        let dir = std::env::temp_dir().join(format!("rawdawg-lock-refresh-{}", std::process::id())).join("Song.rawdawg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("recovery")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        let mut lock = ProjectLock::acquire(&dir, false).unwrap();
        let first = lock.info.clone();
        lock.refresh().unwrap();
        assert!(lock.info.acquired_unix_ms > first.acquired_unix_ms);
        assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&lock.info), "the record follows");
        // taken over meanwhile (the user's choice elsewhere): not rewritten, and said
        let theirs = ProjectLock::acquire(&dir, true).unwrap();
        assert!(matches!(lock.refresh(), Err(LockError::Held(ref h)) if *h == theirs.info));
        assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&theirs.info));
        drop((lock, theirs));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_take_over_that_no_longer_applies_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("rawdawg-lock-if-{}", std::process::id())).join("Song.rawdawg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("recovery")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        let theirs = LockInfo { pid: 1, host: "elsewhere".into(), acquired_unix_ms: now_ms() };
        std::fs::write(dir.join(LOCK_FILE), serde_json::to_vec(&theirs).unwrap()).unwrap();
        let before = std::fs::read(dir.join(LOCK_FILE)).unwrap();
        assert!(matches!(ProjectLock::acquire_if(&dir, true, &|| false), Err(LockError::Changed)));
        assert_eq!(std::fs::read(dir.join(LOCK_FILE)).unwrap(), before, "the owner stays, untouched");
        let taken = ProjectLock::acquire_if(&dir, true, &|| true).unwrap();
        assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&taken.info));
        drop(taken);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
