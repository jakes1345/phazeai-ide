//! Scheduled agent runs: tasks the agent does by itself at set times on this
//! computer, like running the tests every night and saying what broke.
//!
//! A project lists its tasks in `.phazeai/schedules.toml`:
//!
//! ```toml
//! [[task]]
//! name = "nightly-tests"
//! prompt = "Run the test suite. If anything fails, find out why and say which change broke it."
//! at = "02:00"              # every day at 2 AM, this computer's time
//! days = ["weekdays"]       # optional: mon..sun, "weekdays", "weekends"
//! allow = "all"             # read (default), edit or all, as `phazeai -p --allow`
//!
//! [[task]]
//! name = "todo-sweep"
//! prompt = "List new TODO comments since yesterday."
//! every = "6h"              # or "30m", "1h30m"; at least 5 minutes apart
//! worktree = true           # work on the branch phaze/sched-todo-sweep, not your checkout
//! ```
//!
//! Each run is a `phazeai -p … --output-format json` child process (so it gets
//! the same privacy policy, command sandbox and permission rules as any
//! single-prompt run) started by the IDE while it is open, or by `phazeai
//! schedule watch`. What it answered, what it cost and anything it wasn't
//! allowed to do lands in a report under `.phazeai/schedule-runs/<name>/`.
//!
//! Nothing runs until you turn the schedule on for the project ([`approve`]):
//! a schedule file can arrive with a `git pull` or be written by an agent, so
//! the exact file you turned on is remembered (by its SHA-256) and any change
//! to it turns the schedule off again until you look at it and turn it back on.
//!
//! A run missed while the computer was off or the IDE closed happens once at
//! the next check (`catch_up = false` skips it instead). Two checkers (the IDE
//! and `phazeai schedule watch`) never start the same task twice: a run holds
//! a lock file for as long as it lasts.

mod run;
mod state;

pub use run::{
    recover_unreported, report_dir, run_task, RunOutcome, RunStatus, KEEP_REPORTS, LOG_TAIL_LINES,
};
pub use state::{
    approval, approve, disapprove, file_hash, latest_report, load_state, record_skip,
    start_counting, Approval, RunLock, StateFile, TaskState,
};

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use serde::Deserialize;

/// The schedule file, relative to the project root.
pub const FILE: &str = ".phazeai/schedules.toml";
/// Where run reports and the schedule's own bookkeeping live (git-ignored).
pub const RUNS_DIR: &str = ".phazeai/schedule-runs";
/// The shortest gap allowed between two runs of an `every` task.
pub const MIN_EVERY: StdDuration = StdDuration::from_secs(5 * 60);
/// How long a run may take unless the task says otherwise.
pub const DEFAULT_TIMEOUT: StdDuration = StdDuration::from_secs(30 * 60);
/// The longest `timeout_minutes` accepted.
pub const MAX_TIMEOUT: StdDuration = StdDuration::from_secs(24 * 60 * 60);
/// A daily run missed by more than this is skipped when `catch_up = false`.
pub const GRACE: Duration = Duration::minutes(15);

/// A starting schedule file: one example task, turned off.
pub const EXAMPLE: &str = r#"# Tasks the PhazeAI agent does by itself at set times on this computer.
# They run while the IDE is open, or with `phazeai schedule watch`.
# Nothing runs until you turn the schedule on: `phazeai schedule on`
# (or "Scheduled Runs: Turn On" in the IDE's command palette). Any change to
# this file turns it off again until you look at it and turn it back on.
# Reports land in .phazeai/schedule-runs/<name>/.

[[task]]
name = "nightly-tests"
prompt = """
Run this project's test suite. If anything fails, find out why and say
which change most likely broke it. Don't change any files.
"""
at = "02:00"            # 24-hour time on this computer
days = ["weekdays"]     # optional: mon..sun, "weekdays", "weekends"
allow = "all"           # read (default), edit, or all (any command)
timeout_minutes = 30
enabled = false         # set to true (then `phazeai schedule on`)

# [[task]]
# name = "todo-sweep"
# prompt = "List TODO and FIXME comments added since yesterday, with file and line."
# every = "12h"         # or "30m", "1h30m"; at least 5 minutes apart
# worktree = true       # work on branch phaze/sched-todo-sweep, not your checkout
# catch_up = false      # skip a run missed while the computer was off
"#;

/// What a run may do without asking; nobody is there to ask, so anything more
/// is refused and listed in the report. Same levels as `phazeai -p --allow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Allow {
    #[default]
    Read,
    Edit,
    All,
}

impl Allow {
    pub fn as_str(self) -> &'static str {
        match self {
            Allow::Read => "read",
            Allow::Edit => "edit",
            Allow::All => "all",
        }
    }

    fn parse(s: &str) -> Option<Allow> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Some(Allow::Read),
            "edit" => Some(Allow::Edit),
            "all" => Some(Allow::All),
            _ => None,
        }
    }

    /// In plain words, for listings and the turn-on prompt.
    pub fn describe(self) -> &'static str {
        match self {
            Allow::Read => "read only",
            Allow::Edit => "may change files",
            Allow::All => "may change files and run any command",
        }
    }
}

/// When a task runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum When {
    /// Every day at `at` (this computer's local time), or only on `days`
    /// when that is not empty.
    Daily { at: NaiveTime, days: Vec<Weekday> },
    /// Once this long after the last run started.
    Every(StdDuration),
}

impl When {
    fn runs_on(&self, day: Weekday) -> bool {
        match self {
            When::Daily { days, .. } => days.is_empty() || days.contains(&day),
            When::Every(_) => true,
        }
    }

    /// The most recent daily slot at or before `now`, in `now`'s time zone.
    /// None for `Every`, or when no listed day falls in the last week (never).
    pub fn latest_slot<Tz: TimeZone>(&self, now: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let When::Daily { at, .. } = self else {
            return None;
        };
        let tz = now.timezone();
        let today = now.date_naive();
        (0..8).find_map(|back| {
            let day = today - Duration::days(back);
            if !self.runs_on(day.weekday()) {
                return None;
            }
            local_time(&tz, day, *at).filter(|slot| slot <= now)
        })
    }

    /// The first daily slot strictly after `after`. None for `Every`.
    pub fn next_slot<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let When::Daily { at, .. } = self else {
            return None;
        };
        let tz = after.timezone();
        let today = after.date_naive();
        (0..9).find_map(|ahead| {
            let day = today + Duration::days(ahead);
            if !self.runs_on(day.weekday()) {
                return None;
            }
            local_time(&tz, day, *at).filter(|slot| slot > after)
        })
    }

    /// "daily at 02:00", "weekdays at 09:30", "every 6h".
    pub fn describe(&self) -> String {
        match self {
            When::Daily { at, days } => {
                let time = at.format("%H:%M");
                if days.is_empty() {
                    format!("daily at {time}")
                } else if is_set(days, &WEEKDAYS) {
                    format!("weekdays at {time}")
                } else if is_set(days, &WEEKENDS) {
                    format!("weekends at {time}")
                } else {
                    let names: Vec<String> = days.iter().map(|d| d.to_string()).collect();
                    format!("{} at {time}", names.join(", "))
                }
            }
            When::Every(d) => format!("every {}", format_duration(*d)),
        }
    }
}

const WEEKDAYS: [Weekday; 5] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
];
const WEEKENDS: [Weekday; 2] = [Weekday::Sat, Weekday::Sun];

fn is_set(days: &[Weekday], set: &[Weekday]) -> bool {
    days.len() == set.len() && set.iter().all(|d| days.contains(d))
}

/// `day` at `at` in `tz`. A time that doesn't exist that day (the clock jumps
/// forward over it) moves to the first minute after the jump; a time that
/// happens twice (the clock goes back) is the first of the two.
fn local_time<Tz: TimeZone>(tz: &Tz, day: NaiveDate, at: NaiveTime) -> Option<DateTime<Tz>> {
    let naive = day.and_time(at);
    (0..=180).find_map(|m| {
        tz.from_local_datetime(&(naive + Duration::minutes(m)))
            .earliest()
    })
}

/// One scheduled task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// Letters, digits, `-` and `_`: it names the report folder and worktree.
    pub name: String,
    pub prompt: String,
    pub when: When,
    pub allow: Allow,
    /// Work in the agent worktree `sched-<name>` (branch `phaze/sched-<name>`)
    /// instead of the project checkout.
    pub worktree: bool,
    pub enabled: bool,
    /// Run a missed daily slot at the next check (default) or skip it.
    pub catch_up: bool,
    pub timeout: StdDuration,
}

impl Task {
    /// The worktree name used when `worktree = true`.
    pub fn worktree_name(&self) -> String {
        format!("sched-{}", self.name)
    }

    /// "nightly-tests: weekdays at 02:00, may change files and run any
    /// command", for listings and the turn-on question.
    pub fn describe(&self) -> String {
        format!(
            "{}: {}, {}{}{}",
            self.name,
            self.when.describe(),
            self.allow.describe(),
            if self.worktree {
                ", in its own worktree"
            } else {
                ""
            },
            if self.enabled {
                ""
            } else {
                " (enabled = false)"
            }
        )
    }
}

/// A project's schedule file, checked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schedule {
    pub tasks: Vec<Task>,
}

impl Schedule {
    /// `<root>/.phazeai/schedules.toml`.
    pub fn path(root: &Path) -> PathBuf {
        root.join(FILE)
    }

    /// Load the project's schedule. `Ok(None)` when there is no schedule file.
    pub fn load(root: &Path) -> Result<Option<Schedule>, String> {
        let path = Self::path(root);
        match std::fs::read_to_string(&path) {
            Ok(text) => Schedule::parse(&text).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("couldn't read {FILE}: {e}")),
        }
    }

    /// Parse and check a schedule file's text. Every problem names its task.
    pub fn parse(text: &str) -> Result<Schedule, String> {
        let raw: RawFile = toml::from_str(text).map_err(|e| format!("{FILE}: {e}"))?;
        let mut tasks: Vec<Task> = Vec::with_capacity(raw.task.len());
        for (i, t) in raw.task.into_iter().enumerate() {
            let label = if t.name.trim().is_empty() {
                format!("task {}", i + 1)
            } else {
                format!("task \"{}\"", t.name.trim())
            };
            let task = t.check().map_err(|e| format!("{FILE}, {label}: {e}"))?;
            if tasks.iter().any(|o| o.name == task.name) {
                return Err(format!("{FILE}: two tasks are named \"{}\"", task.name));
            }
            tasks.push(task);
        }
        Ok(Schedule { tasks })
    }

    pub fn get(&self, name: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.name == name)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    task: Vec<RawTask>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTask {
    #[serde(default)]
    name: String,
    #[serde(default)]
    prompt: String,
    at: Option<String>,
    days: Option<Vec<String>>,
    every: Option<String>,
    allow: Option<String>,
    #[serde(default)]
    worktree: bool,
    enabled: Option<bool>,
    catch_up: Option<bool>,
    timeout_minutes: Option<u64>,
}

impl RawTask {
    fn check(self) -> Result<Task, String> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err("needs a name".into());
        }
        if name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("a name may only hold letters, digits, - and _ (64 at most)".into());
        }
        let prompt = self.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("needs a prompt".into());
        }
        let when = match (self.at, self.every) {
            (Some(_), Some(_)) => return Err("give either `at` or `every`, not both".into()),
            (None, None) => return Err("needs `at = \"HH:MM\"` or `every = \"6h\"`".into()),
            (Some(at), None) => {
                let at = parse_clock(&at)?;
                let days = match self.days {
                    Some(days) => parse_days(&days)?,
                    None => Vec::new(),
                };
                When::Daily { at, days }
            }
            (None, Some(every)) => {
                if self.days.is_some() {
                    return Err("`days` goes with `at`, not `every`".into());
                }
                let d = parse_duration(&every)?;
                if d < MIN_EVERY {
                    return Err(format!(
                        "`every` must be at least {}",
                        format_duration(MIN_EVERY)
                    ));
                }
                When::Every(d)
            }
        };
        let allow = match self.allow {
            Some(a) => Allow::parse(&a).ok_or("`allow` is read, edit or all")?,
            None => Allow::Read,
        };
        let timeout = match self.timeout_minutes {
            Some(0) => return Err("`timeout_minutes` must be at least 1".into()),
            Some(m) => {
                let t = StdDuration::from_secs(m.saturating_mul(60));
                if t > MAX_TIMEOUT {
                    return Err("`timeout_minutes` is at most 1440 (a day)".into());
                }
                t
            }
            None => DEFAULT_TIMEOUT,
        };
        Ok(Task {
            name,
            prompt,
            when,
            allow,
            worktree: self.worktree,
            enabled: self.enabled.unwrap_or(true),
            catch_up: self.catch_up.unwrap_or(true),
            timeout,
        })
    }
}

/// "02:00", "9:30" → a time of day (24-hour clock).
fn parse_clock(s: &str) -> Result<NaiveTime, String> {
    let s = s.trim();
    let bad = || format!("`at = \"{s}\"` isn't a 24-hour time like \"02:00\" or \"17:30\"");
    let (h, m) = s.split_once(':').ok_or_else(bad)?;
    let h: u32 = h.trim().parse().map_err(|_| bad())?;
    let m: u32 = m.trim().parse().map_err(|_| bad())?;
    NaiveTime::from_hms_opt(h, m, 0).ok_or_else(bad)
}

fn parse_days(days: &[String]) -> Result<Vec<Weekday>, String> {
    let mut out: Vec<Weekday> = Vec::new();
    for d in days {
        let add: &[Weekday] = match d.trim().to_ascii_lowercase().as_str() {
            "weekdays" => &WEEKDAYS,
            "weekends" => &WEEKENDS,
            "mon" | "monday" => &[Weekday::Mon],
            "tue" | "tues" | "tuesday" => &[Weekday::Tue],
            "wed" | "wednesday" => &[Weekday::Wed],
            "thu" | "thur" | "thurs" | "thursday" => &[Weekday::Thu],
            "fri" | "friday" => &[Weekday::Fri],
            "sat" | "saturday" => &[Weekday::Sat],
            "sun" | "sunday" => &[Weekday::Sun],
            other => {
                return Err(format!(
                    "`days` has \"{other}\"; use mon..sun, \"weekdays\" or \"weekends\""
                ))
            }
        };
        for day in add {
            if !out.contains(day) {
                out.push(*day);
            }
        }
    }
    if out.is_empty() {
        return Err("`days` is empty; leave it out to run every day".into());
    }
    out.sort_by_key(|d| d.num_days_from_monday());
    Ok(out)
}

/// "6h", "30m", "1h30m", "2d" → a duration.
fn parse_duration(s: &str) -> Result<StdDuration, String> {
    let text = s.trim().to_ascii_lowercase();
    let bad = || format!("`every = \"{s}\"` isn't a duration like \"30m\", \"6h\" or \"1h30m\"");
    if text.is_empty() {
        return Err(bad());
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        if c == ' ' {
            continue;
        }
        let unit = match c {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => return Err(bad()),
        };
        let n: u64 = num.parse().map_err(|_| bad())?;
        num.clear();
        total = total
            .checked_add(n.checked_mul(unit).ok_or_else(bad)?)
            .ok_or_else(bad)?;
    }
    if !num.is_empty() {
        return Err(bad());
    }
    Ok(StdDuration::from_secs(total))
}

/// 21600s → "6h", 5400s → "1h30m".
pub fn format_duration(d: StdDuration) -> String {
    let mut s = d.as_secs();
    let mut out = String::new();
    for (unit, label) in [(86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")] {
        if s >= unit {
            out.push_str(&format!("{}{label}", s / unit));
            s %= unit;
        }
    }
    if out.is_empty() {
        out.push_str("0s");
    }
    out
}

/// What a check finds for one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Due {
    /// Not yet; the next run is at this time (UTC).
    Later(DateTime<Utc>),
    /// Run it now. `slot` is the time it was meant to run.
    Now { slot: DateTime<Utc> },
    /// A daily slot was missed by more than [`GRACE`] and the task has
    /// `catch_up = false`: record it as skipped and wait for the next one.
    Missed { slot: DateTime<Utc> },
    /// `enabled = false`.
    Off,
}

/// Whether `task` should run at `now`, given what was recorded for it.
/// `now` carries the time zone daily times are read in (local time in use).
///
/// A task with no record (`state` is None) counts from `now`: a schedule that
/// was just turned on does not fire every task at once.
pub fn due<Tz: TimeZone>(task: &Task, state: Option<&TaskState>, now: &DateTime<Tz>) -> Due {
    if !task.enabled {
        return Due::Off;
    }
    let now_utc = now.with_timezone(&Utc);
    let baseline = state.map(TaskState::baseline).unwrap_or(now_utc);
    match &task.when {
        When::Every(interval) => {
            let next = baseline + Duration::from_std(*interval).unwrap_or(Duration::days(1));
            if next <= now_utc {
                Due::Now { slot: next }
            } else {
                Due::Later(next)
            }
        }
        When::Daily { .. } => {
            let tz = now.timezone();
            if let Some(slot) = task.when.latest_slot(now) {
                let slot_utc = slot.with_timezone(&Utc);
                if slot_utc > baseline {
                    if !task.catch_up && now_utc - slot_utc > GRACE {
                        return Due::Missed { slot: slot_utc };
                    }
                    return Due::Now { slot: slot_utc };
                }
            }
            let from = baseline.with_timezone(&tz).max(now.clone());
            match task.when.next_slot(&from) {
                Some(next) => Due::Later(next.with_timezone(&Utc)),
                None => Due::Off,
            }
        }
    }
}

/// What a check of a project's schedule did, as it happens.
#[derive(Debug, Clone)]
pub enum CheckEvent {
    /// The schedule file exists but isn't turned on (or changed since).
    NotOn(Approval),
    /// The schedule file couldn't be read or has a mistake.
    Invalid(String),
    /// A missed daily run was skipped (`catch_up = false`).
    Skipped { task: String, slot: DateTime<Utc> },
    /// A task is starting.
    Started(String),
    /// A task finished (or couldn't start); see its report.
    Finished(RunOutcome),
}

/// Check `root`'s schedule once and run every task that is due, one after
/// another, with the `phazeai` program at `cli`. Does nothing unless the
/// schedule is turned on ([`approval`] is [`Approval::On`]). `stop` ends a
/// running task early and stops the check. `event` hears what happens.
pub fn run_due(cli: &Path, root: &Path, stop: &AtomicBool, event: impl FnMut(CheckEvent)) {
    run_due_with(cli, root, approval(root), Local::now(), stop, event)
}

pub(crate) fn run_due_with<Tz: TimeZone>(
    cli: &Path,
    root: &Path,
    approval: Approval,
    now: DateTime<Tz>,
    stop: &AtomicBool,
    mut event: impl FnMut(CheckEvent),
) {
    use std::sync::atomic::Ordering;
    match approval {
        Approval::On => {}
        Approval::NoFile => return,
        other => {
            event(CheckEvent::NotOn(other));
            return;
        }
    }
    let schedule = match Schedule::load(root) {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(e) => {
            event(CheckEvent::Invalid(e));
            return;
        }
    };
    let state = match StateFile::sync(root, &schedule, now.with_timezone(&Utc)) {
        Ok(s) => s,
        Err(e) => {
            event(CheckEvent::Invalid(format!(
                "couldn't write {RUNS_DIR}: {e}"
            )));
            return;
        }
    };
    for task in &schedule.tasks {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        recover_unreported(root, task);
        match due(task, state.tasks.get(&task.name), &now) {
            Due::Now { .. } => {
                if RunLock::is_held(root, task) {
                    continue;
                }
                event(CheckEvent::Started(task.name.clone()));
                let outcome = run_task(cli, root, task, stop);
                event(CheckEvent::Finished(outcome));
            }
            Due::Missed { slot } => {
                let _ = record_skip(root, &task.name, slot);
                event(CheckEvent::Skipped {
                    task: task.name.clone(),
                    slot,
                });
            }
            Due::Later(_) | Due::Off => {}
        }
    }
}

/// When `task` runs next, in local time, given the recorded state. None when
/// it is turned off. A task that is due now answers `now`.
pub fn next_run(
    task: &Task,
    state: Option<&TaskState>,
    now: DateTime<Local>,
) -> Option<DateTime<Local>> {
    match due(task, state, &now) {
        Due::Later(t) => Some(t.with_timezone(&Local)),
        Due::Now { .. } => Some(now),
        Due::Missed { .. } => task.when.next_slot(&now),
        Due::Off => None,
    }
}

#[cfg(test)]
mod tests;
