//! Running one scheduled task: a `phazeai -p … --output-format json` child
//! process with a time limit, then a Markdown report of what came back.

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Local, Utc};
use serde_json::Value;

use super::state::{ensure_runs_dir, RunLock, StateFile, TaskState};
use super::{format_duration, Task, RUNS_DIR};

/// Reports kept per task; older ones are deleted after each run.
pub const KEEP_REPORTS: usize = 30;
/// Lines of the run's error output kept in a report.
pub const LOG_TAIL_LINES: usize = 40;

/// `.phazeai/schedule-runs/<name>/`.
pub fn report_dir(root: &Path, task: &str) -> PathBuf {
    root.join(RUNS_DIR).join(task)
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// The agent finished and answered.
    Done,
    /// The agent stopped with an error (no key, model unreachable, …) or the
    /// process failed.
    Failed,
    /// It ran past the task's time limit and was stopped.
    TimedOut,
    /// Stopped from outside (the IDE closing, Ctrl+C on `watch`).
    Stopped,
    /// The `phazeai` program couldn't be started.
    CouldNotStart,
    /// Another checker is running this task right now; nothing was done.
    AlreadyRunning,
}

impl RunStatus {
    pub fn word(self) -> &'static str {
        match self {
            RunStatus::Done => "done",
            RunStatus::Failed => "failed",
            RunStatus::TimedOut => "timed out",
            RunStatus::Stopped => "stopped",
            RunStatus::CouldNotStart => "couldn't start",
            RunStatus::AlreadyRunning => "already running",
        }
    }
}

/// What one run came to.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub task: String,
    pub started: DateTime<Local>,
    pub seconds: f64,
    pub status: RunStatus,
    /// The agent's answer (empty when it failed).
    pub answer: String,
    pub error: Option<String>,
    /// None when the model has no price (local models) or nothing ran.
    pub cost_usd: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model: String,
    /// Tool calls refused because the task's `allow` level didn't cover
    /// them: "bash: cargo test (needs all)".
    pub denials: Vec<String>,
    /// The report written for this run, absolute.
    pub report: Option<PathBuf>,
}

impl RunOutcome {
    fn new(task: &str, started: DateTime<Local>, status: RunStatus) -> Self {
        RunOutcome {
            task: task.to_string(),
            started,
            seconds: 0.0,
            status,
            answer: String::new(),
            error: None,
            cost_usd: None,
            input_tokens: 0,
            output_tokens: 0,
            model: String::new(),
            denials: Vec::new(),
            report: None,
        }
    }

    /// An outcome for `task` starting now, with nothing run yet (callers
    /// fill in the rest; also handy for tests).
    pub fn starting_now(task: &str, status: RunStatus) -> Self {
        RunOutcome::new(task, Local::now(), status)
    }

    /// One line for a notification: "nightly-tests done: All 412 tests pass."
    pub fn summary(&self) -> String {
        let detail = match self.status {
            RunStatus::Done => first_line(&self.answer),
            _ => self.error.as_deref().map(first_line).unwrap_or_default(),
        };
        let mut line = format!("Scheduled run {} {}", self.task, self.status.word());
        if !detail.is_empty() {
            line.push_str(": ");
            line.push_str(&detail);
        }
        if !self.denials.is_empty() {
            line.push_str(&format!(
                " ({} step{} not allowed)",
                self.denials.len(),
                if self.denials.len() == 1 { "" } else { "s" }
            ));
        }
        line
    }
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = line.chars().take(100).collect();
    if line.chars().count() > 100 {
        out.push('…');
    }
    out
}

/// The command-line arguments of a task's run.
pub(super) fn child_args(task: &Task) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        task.prompt.clone(),
        "--allow".to_string(),
        task.allow.as_str().to_string(),
        "--output-format".to_string(),
        "json".to_string(),
    ];
    if task.worktree {
        args.push("--worktree".into());
        args.push(task.worktree_name());
    }
    args
}

/// Run `task` now with the `phazeai` program at `cli`, in the project at
/// `root`, and write its report. Waits until the run ends (up to the task's
/// time limit); set `stop` to end it early. Records the run in the state
/// file. Returns [`RunStatus::AlreadyRunning`] without doing anything when
/// another checker holds the task's lock.
pub fn run_task(cli: &Path, root: &Path, task: &Task, stop: &AtomicBool) -> RunOutcome {
    let started = Local::now();
    let lock = match RunLock::acquire(root, task) {
        Ok(Some(lock)) => lock,
        Ok(None) => return RunOutcome::new(&task.name, started, RunStatus::AlreadyRunning),
        Err(e) => {
            let mut out = RunOutcome::new(&task.name, started, RunStatus::CouldNotStart);
            out.error = Some(format!("couldn't write {RUNS_DIR}: {e}"));
            return out;
        }
    };
    let started_utc = started.with_timezone(&Utc);
    let _ = StateFile::update(root, |state| {
        let entry = state
            .tasks
            .entry(task.name.clone())
            .or_insert_with(|| TaskState::new(started_utc));
        entry.last_start = Some(started_utc);
    });

    let dir = report_dir(root, &task.name);
    let stamp = started.format("%Y%m%d-%H%M%S").to_string();
    let out_path = dir.join(format!("{stamp}.out.json"));
    let log_path = dir.join(format!("{stamp}.log"));
    let clock = Instant::now();
    let mut outcome = execute(cli, root, task, &lock, &out_path, &log_path, stop, started);
    outcome.seconds = clock.elapsed().as_secs_f64();

    let log_tail = tail_lines(&std::fs::read_to_string(&log_path).unwrap_or_default());
    let report_path = dir.join(format!("{stamp}.md"));
    let report = report_text(task, &outcome, &log_tail);
    if std::fs::write(&report_path, report).is_ok() {
        outcome.report = Some(report_path.clone());
    }
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&log_path);
    prune_reports(&dir, KEEP_REPORTS);

    let ended = Utc::now();
    let status = outcome.status.word().to_string();
    let rel = report_path
        .strip_prefix(root)
        .unwrap_or(&report_path)
        .to_string_lossy()
        .into_owned();
    let _ = StateFile::update(root, |state| {
        let entry = state
            .tasks
            .entry(task.name.clone())
            .or_insert_with(|| TaskState::new(started_utc));
        entry.last_end = Some(ended);
        entry.last_status = Some(status);
        entry.last_report = Some(rel);
    });
    drop(lock);
    outcome
}

#[allow(clippy::too_many_arguments)]
fn execute(
    cli: &Path,
    root: &Path,
    task: &Task,
    lock: &RunLock,
    out_path: &Path,
    log_path: &Path,
    stop: &AtomicBool,
    started: DateTime<Local>,
) -> RunOutcome {
    let mut outcome = RunOutcome::new(&task.name, started, RunStatus::Failed);
    let files = ensure_runs_dir(root).and_then(|_| {
        let out = std::fs::File::create(out_path)?;
        let log = std::fs::File::create(log_path)?;
        Ok((out, log))
    });
    let (out, log) = match files {
        Ok(f) => f,
        Err(e) => {
            outcome.status = RunStatus::CouldNotStart;
            outcome.error = Some(format!("couldn't write {RUNS_DIR}: {e}"));
            return outcome;
        }
    };
    let mut cmd = crate::process::std_command(cli);
    cmd.args(child_args(task))
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(log))
        .env("PHAZEAI_SCHEDULED_TASK", &task.name);
    #[cfg(unix)]
    {
        // Its own process group, so stopping the run also stops whatever
        // commands the agent started.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            outcome.status = RunStatus::CouldNotStart;
            outcome.error = Some(format!("couldn't start {}: {e}", cli.display()));
            return outcome;
        }
    };
    let _ = lock.set_child(child.id());

    let deadline = Instant::now() + task.timeout;
    let exit = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if stop.load(Ordering::Relaxed) {
            end_child(&mut child);
            outcome.status = RunStatus::Stopped;
            outcome.error = Some("stopped before it finished".into());
            return outcome;
        }
        if Instant::now() >= deadline {
            end_child(&mut child);
            outcome.status = RunStatus::TimedOut;
            outcome.error = Some(format!(
                "stopped after {}, the task's time limit (timeout_minutes)",
                format_duration(task.timeout)
            ));
            return outcome;
        }
        std::thread::sleep(StdDuration::from_millis(200));
    };

    let stdout = std::fs::read_to_string(out_path).unwrap_or_default();
    match parse_result(&stdout) {
        Some(result) => {
            apply_result(&mut outcome, &result);
            if outcome.status == RunStatus::Done && !exit.is_some_and(|s| s.success()) {
                outcome.status = RunStatus::Failed;
            }
        }
        None => {
            outcome.status = RunStatus::Failed;
            outcome.error = Some(match exit {
                Some(s) => format!("the agent ended ({s}) without a result; see the log below"),
                None => "the agent ended without a result; see the log below".into(),
            });
        }
    }
    outcome
}

/// Stop a run and everything it started: SIGTERM to the process group, then
/// SIGKILL if it is still there after three seconds.
fn end_child(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            let until = Instant::now() + StdDuration::from_secs(3);
            while Instant::now() < until {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    return;
                }
                std::thread::sleep(StdDuration::from_millis(50));
            }
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The `{"type": "result", …}` object `phazeai -p --output-format json`
/// prints last.
pub(super) fn parse_result(stdout: &str) -> Option<Value> {
    let is_result = |v: &Value| v.get("type").and_then(Value::as_str) == Some("result");
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        if is_result(&v) {
            return Some(v);
        }
    }
    stdout
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find(is_result)
}

pub(super) fn apply_result(outcome: &mut RunOutcome, v: &Value) {
    let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    outcome.status = if is_error {
        RunStatus::Failed
    } else {
        RunStatus::Done
    };
    outcome.answer = v
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    outcome.error = v.get("error").and_then(Value::as_str).map(str::to_string);
    outcome.cost_usd = v.get("total_cost_usd").and_then(Value::as_f64);
    outcome.model = v
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(u) = v.get("usage") {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        outcome.input_tokens =
            n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens");
        outcome.output_tokens = n("output_tokens");
    }
    outcome.denials = v
        .get("permission_denials")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|d| {
                    let call = d.get("call").and_then(Value::as_str).unwrap_or("?");
                    match d.get("needs").and_then(Value::as_str) {
                        Some(needs) => format!("{call} (needs {needs})"),
                        None => call.to_string(),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
}

fn tail_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(LOG_TAIL_LINES);
    lines[from..].join("\n")
}

/// The Markdown report of one run.
pub(super) fn report_text(task: &Task, o: &RunOutcome, log_tail: &str) -> String {
    let mut r = String::new();
    r.push_str(&format!("# Scheduled run: {}\n\n", task.name));
    r.push_str(&format!(
        "- **Result:** {}\n",
        match o.status {
            RunStatus::Done => "done".to_string(),
            other => other.word().to_string(),
        }
    ));
    r.push_str(&format!(
        "- **Started:** {}\n",
        o.started.format("%Y-%m-%d %H:%M:%S %Z")
    ));
    r.push_str(&format!(
        "- **Took:** {}\n",
        format_duration(StdDuration::from_secs(o.seconds.round() as u64))
    ));
    r.push_str(&format!("- **When:** {}\n", task.when.describe()));
    r.push_str(&format!(
        "- **Allowed:** {} ({})\n",
        task.allow.as_str(),
        task.allow.describe()
    ));
    if task.worktree {
        r.push_str(&format!(
            "- **Worked on branch:** phaze/{} (merge it with `phazeai worktree merge {}`)\n",
            task.worktree_name(),
            task.worktree_name()
        ));
    }
    if !o.model.is_empty() {
        r.push_str(&format!("- **Model:** {}\n", o.model));
    }
    if o.input_tokens + o.output_tokens > 0 {
        r.push_str(&format!(
            "- **Tokens:** {} in, {} out\n",
            o.input_tokens, o.output_tokens
        ));
    }
    if o.input_tokens + o.output_tokens > 0 {
        match o.cost_usd {
            Some(c) => r.push_str(&format!("- **Cost:** ${c:.4}\n")),
            None => r.push_str("- **Cost:** not priced (local or unknown model)\n"),
        }
    }
    r.push_str("\n## Task\n\n");
    r.push_str(&task.prompt);
    r.push('\n');
    if let Some(e) = &o.error {
        r.push_str("\n## What went wrong\n\n");
        r.push_str(e);
        r.push('\n');
    }
    if !o.answer.trim().is_empty() {
        r.push_str("\n## Answer\n\n");
        r.push_str(o.answer.trim());
        r.push('\n');
    }
    if !o.denials.is_empty() {
        r.push_str(&format!(
            "\n## Steps it wasn't allowed to take\n\nThis task has `allow = \"{}\"`. To let it do these, raise `allow` in `{}` (and turn the schedule on again).\n\n",
            task.allow.as_str(),
            super::FILE
        ));
        for d in &o.denials {
            r.push_str(&format!("- `{}`\n", d.replace('`', "'")));
        }
    }
    if !log_tail.trim().is_empty() && o.status != RunStatus::Done {
        r.push_str("\n## Log (last lines)\n\n```text\n");
        r.push_str(&log_tail.replace("```", "'''"));
        r.push_str("\n```\n");
    }
    r
}

/// Write the reports of runs whose checker went away before they ended
/// (the IDE closed mid-run): their output is still on disk with no report.
/// Does nothing while the task's lock is held.
pub fn recover_unreported(root: &Path, task: &Task) {
    if RunLock::is_held(root, task) {
        return;
    }
    let dir = report_dir(root, &task.name);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let leftovers: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.to_string_lossy().ends_with(".out.json"))
        .collect();
    for out_path in leftovers {
        let name = out_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stamp = name.trim_end_matches(".out.json").to_string();
        let log_path = dir.join(format!("{stamp}.log"));
        let report_path = dir.join(format!("{stamp}.md"));
        let started = chrono::NaiveDateTime::parse_from_str(&stamp, "%Y%m%d-%H%M%S")
            .ok()
            .and_then(|n| n.and_local_timezone(Local).earliest())
            .unwrap_or_else(Local::now);
        let mut outcome = RunOutcome::new(&task.name, started, RunStatus::Failed);
        let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
        match parse_result(&stdout) {
            Some(result) => apply_result(&mut outcome, &result),
            None => {
                outcome.error = Some(
                    "the program that started this run closed before it finished, and the run left no result"
                        .into(),
                )
            }
        }
        let log_tail = tail_lines(&std::fs::read_to_string(&log_path).unwrap_or_default());
        if !report_path.exists() {
            let mut text = report_text(task, &outcome, &log_tail);
            text.push_str(
                "\n_This run kept going after the program that started it closed; its length isn't known._\n",
            );
            let _ = std::fs::write(&report_path, text);
        }
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_file(&log_path);
    }
    prune_reports(&dir, KEEP_REPORTS);
}

/// Keep the newest `keep` reports in `dir`.
fn prune_reports(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut reports: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    reports.sort();
    let extra = reports.len().saturating_sub(keep);
    for old in &reports[..extra] {
        let _ = std::fs::remove_file(old);
    }
}
