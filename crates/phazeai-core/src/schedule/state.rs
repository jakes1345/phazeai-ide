//! What the schedule remembers between checks: when each task last ran (the
//! state file), which task is running right now (lock files), and which
//! schedule file the user turned on (approvals, kept outside the project).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Schedule, Task, FILE, RUNS_DIR};

/// What is recorded for one task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskState {
    /// When this task was first seen; nothing before it is "missed".
    pub since: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_end: Option<DateTime<Utc>>,
    /// "done", "failed", "timed out", "stopped", "couldn't start".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// The last report, relative to the project root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report: Option<String>,
    /// The last daily slot skipped because `catch_up = false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_skipped: Option<DateTime<Utc>>,
}

impl TaskState {
    pub fn new(since: DateTime<Utc>) -> Self {
        TaskState {
            since,
            last_start: None,
            last_end: None,
            last_status: None,
            last_report: None,
            last_skipped: None,
        }
    }

    /// The time the next run is counted from: the later of when the task was
    /// first seen, last started and last skipped.
    pub fn baseline(&self) -> DateTime<Utc> {
        [Some(self.since), self.last_start, self.last_skipped]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(self.since)
    }
}

/// `.phazeai/schedule-runs/state.json`: task name → [`TaskState`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskState>,
}

fn runs_dir(root: &Path) -> PathBuf {
    root.join(RUNS_DIR)
}

fn state_path(root: &Path) -> PathBuf {
    runs_dir(root).join("state.json")
}

/// Make `.phazeai/schedule-runs/` with a `.gitignore` that keeps reports and
/// bookkeeping out of the repository.
pub(super) fn ensure_runs_dir(root: &Path) -> std::io::Result<PathBuf> {
    let dir = runs_dir(root);
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(
            &ignore,
            "# Scheduled-run reports and bookkeeping (PhazeAI)\n*\n",
        )?;
    }
    Ok(dir)
}

/// The recorded state of `root`'s schedule. A missing or unreadable file is
/// an empty state (every task then counts from now).
pub fn load_state(root: &Path) -> StateFile {
    std::fs::read_to_string(state_path(root))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

impl StateFile {
    /// Change the state on disk under a lock, so the IDE and `phazeai
    /// schedule watch` changing different tasks at once don't lose either
    /// change. Returns the state as written.
    pub fn update(root: &Path, change: impl FnOnce(&mut StateFile)) -> std::io::Result<StateFile> {
        let dir = ensure_runs_dir(root)?;
        let _guard = FileLock::acquire(&dir.join("state.lock"), StdDuration::from_secs(5))?;
        let mut state = load_state(root);
        change(&mut state);
        write_atomic(
            &state_path(root),
            serde_json::to_string_pretty(&state)
                .map_err(std::io::Error::other)?
                .as_bytes(),
        )?;
        Ok(state)
    }

    /// Give every task of `schedule` without a record one that starts at
    /// `now`, and drop records of tasks no longer in the file.
    pub fn sync(
        root: &Path,
        schedule: &Schedule,
        now: DateTime<Utc>,
    ) -> std::io::Result<StateFile> {
        let current = load_state(root);
        let missing = schedule
            .tasks
            .iter()
            .any(|t| !current.tasks.contains_key(&t.name));
        let stale = current.tasks.keys().any(|k| schedule.get(k).is_none());
        if !missing && !stale {
            return Ok(current);
        }
        StateFile::update(root, |state| {
            state.tasks.retain(|k, _| schedule.get(k).is_some());
            for t in &schedule.tasks {
                state
                    .tasks
                    .entry(t.name.clone())
                    .or_insert_with(|| TaskState::new(now));
            }
        })
    }
}

/// Start counting `schedule`'s tasks from now: called when the schedule is
/// turned on, so tasks added since the last check don't all fire at once.
pub fn start_counting(root: &Path, schedule: &Schedule) -> std::io::Result<()> {
    StateFile::sync(root, schedule, Utc::now()).map(|_| ())
}

/// Note that a missed daily slot of `task` was skipped (`catch_up = false`).
pub fn record_skip(root: &Path, task: &str, slot: DateTime<Utc>) -> std::io::Result<()> {
    StateFile::update(root, |state| {
        let entry = state
            .tasks
            .entry(task.to_string())
            .or_insert_with(|| TaskState::new(slot));
        entry.last_skipped = Some(slot);
        entry.last_status = Some("skipped (missed)".into());
    })
    .map(|_| ())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A short-lived lock: a file made with `create_new`, removed on drop. One
/// left behind by a crash is taken over after 30 seconds.
struct FileLock(PathBuf);

impl FileLock {
    fn acquire(path: &Path, wait: StdDuration) -> std::io::Result<FileLock> {
        let start = Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(_) => return Ok(FileLock(path.to_path_buf())),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let old = std::fs::metadata(path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > StdDuration::from_secs(30));
                    if old {
                        let _ = std::fs::remove_file(path);
                        continue;
                    }
                    if start.elapsed() > wait {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            format!("{} is locked", path.display()),
                        ));
                    }
                    std::thread::sleep(StdDuration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Held for as long as a task runs, so a second checker doesn't start it
/// again. `.phazeai/schedule-runs/<name>/running.lock` holds the checker's
/// process id, the start time and the run's process id; a lock whose
/// processes are both gone, or that is older than the task's time limit plus
/// ten minutes (the run is then ended), is stale and taken over.
#[derive(Debug)]
pub struct RunLock {
    path: PathBuf,
}

impl RunLock {
    /// Take the lock for `task`, or None when a live run holds it.
    pub fn acquire(root: &Path, task: &Task) -> std::io::Result<Option<RunLock>> {
        let dir = super::report_dir(root, &task.name);
        ensure_runs_dir(root)?;
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("running.lock");
        for _ in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    writeln!(f, "{} {}", std::process::id(), Utc::now().to_rfc3339())?;
                    return Ok(Some(RunLock { path }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if lock_is_stale(&path, task.timeout) {
                        // A run left over past its time limit (its checker
                        // gone) is ended before a new one starts.
                        if let Some(child) = read_lock(&path).and_then(|l| l.child) {
                            end_group(child);
                        }
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Note the run's process id in the lock, so the run still counts as
    /// running if the checker that started it goes away first (the IDE
    /// closing): it keeps running, and nothing starts it again meanwhile.
    pub fn set_child(&self, pid: u32) -> std::io::Result<()> {
        let owner = read_lock(&self.path).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "the run lock is gone")
        })?;
        std::fs::write(
            &self.path,
            format!("{} {} {pid}\n", owner.pid, owner.started.to_rfc3339()),
        )
    }

    /// Whether some process is running `task` now.
    pub fn is_held(root: &Path, task: &Task) -> bool {
        let path = super::report_dir(root, &task.name).join("running.lock");
        path.exists() && !lock_is_stale(&path, task.timeout)
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct LockInfo {
    pid: u32,
    started: DateTime<Utc>,
    child: Option<u32>,
}

/// "<checker pid> <start time> [<run pid>]".
fn read_lock(path: &Path) -> Option<LockInfo> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let started = DateTime::parse_from_rfc3339(parts.next()?)
        .ok()?
        .with_timezone(&Utc);
    let child = parts.next().and_then(|p| p.parse().ok());
    Some(LockInfo {
        pid,
        started,
        child,
    })
}

fn lock_is_stale(path: &Path, timeout: StdDuration) -> bool {
    if !path.exists() {
        return false;
    }
    let Some(lock) = read_lock(path) else {
        // Just made and not written yet, or unreadable: stale once the file
        // is old enough.
        return std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > StdDuration::from_secs(60));
    };
    let limit = chrono::Duration::from_std(timeout + StdDuration::from_secs(600))
        .unwrap_or(chrono::Duration::days(2));
    if Utc::now() - lock.started > limit {
        return true;
    }
    !process_alive(lock.pid) && !lock.child.is_some_and(process_alive)
}

/// Stop a left-over run and what it started (its own process group), when
/// the process is still a scheduled run: process ids get reused, so on Linux
/// its command line must still be ours; elsewhere it is left alone.
#[cfg(unix)]
pub(super) fn end_group(pid: u32) {
    let ours = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            let cmd = String::from_utf8_lossy(&b);
            cmd.contains("--output-format") && cmd.contains("phazeai")
        })
        .unwrap_or(false);
    if !ours {
        return;
    }
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        if pid > 1 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(not(unix))]
pub(super) fn end_group(_pid: u32) {}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 checks the process exists without touching it. EPERM means it
    // exists but belongs to someone else.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    // No cheap check without extra dependencies: rely on the age limit.
    true
}

/// Whether the project's schedule may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// No schedule file.
    NoFile,
    /// Never turned on for this project.
    Off,
    /// Turned on, and the file is exactly the one that was turned on.
    On,
    /// Turned on once, but the file changed since: off until turned on again.
    Changed,
}

/// SHA-256 of a schedule file's bytes, as lowercase hex.
pub fn file_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn approvals_path() -> PathBuf {
    crate::config::Settings::config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("schedule-approvals.json")
}

fn project_key(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn load_approvals(store: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(store)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Whether `root`'s schedule is turned on (see [`Approval`]).
pub fn approval(root: &Path) -> Approval {
    approval_in(&approvals_path(), root)
}

pub(super) fn approval_in(store: &Path, root: &Path) -> Approval {
    let bytes = match std::fs::read(root.join(FILE)) {
        Ok(b) => b,
        Err(_) => return Approval::NoFile,
    };
    match load_approvals(store).get(&project_key(root)) {
        None => Approval::Off,
        Some(hash) if *hash == file_hash(&bytes) => Approval::On,
        Some(_) => Approval::Changed,
    }
}

/// Turn the schedule on for `root`: exactly the file whose bytes are
/// `contents` (read them once, show them, then pass the same bytes here).
pub fn approve(root: &Path, contents: &[u8]) -> std::io::Result<()> {
    approve_in(&approvals_path(), root, contents)
}

pub(super) fn approve_in(store: &Path, root: &Path, contents: &[u8]) -> std::io::Result<()> {
    edit_approvals(store, |map| {
        map.insert(project_key(root), file_hash(contents));
    })
}

/// Turn the schedule off for `root`.
pub fn disapprove(root: &Path) -> std::io::Result<()> {
    disapprove_in(&approvals_path(), root)
}

pub(super) fn disapprove_in(store: &Path, root: &Path) -> std::io::Result<()> {
    edit_approvals(store, |map| {
        map.remove(&project_key(root));
    })
}

fn edit_approvals(
    store: &Path,
    change: impl FnOnce(&mut BTreeMap<String, String>),
) -> std::io::Result<()> {
    let dir = store.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let lock = store.with_extension("lock");
    let _guard = FileLock::acquire(&lock, StdDuration::from_secs(5))?;
    let mut map = load_approvals(store);
    change(&mut map);
    write_atomic(
        store,
        serde_json::to_string_pretty(&map)
            .map_err(std::io::Error::other)?
            .as_bytes(),
    )
}

/// The newest report of `task`, if any.
pub fn latest_report(root: &Path, task: &str) -> Option<PathBuf> {
    let dir = super::report_dir(root, task);
    let mut reports: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    // Names are timestamps (`20261213-020000.md`), so the order is by time.
    reports.sort();
    reports.pop()
}
