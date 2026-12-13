//! `phazeai schedule …`: tasks the agent does by itself at set times, listed
//! in `.phazeai/schedules.toml` (see [`phazeai_core::schedule`]).
//!
//! The IDE runs them while it is open; `phazeai schedule watch` runs them
//! from a terminal (or a login item / systemd user service) without the IDE.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Local;
use phazeai_core::schedule::{
    self, approval, Approval, CheckEvent, RunStatus, Schedule, StateFile, Task,
};

#[derive(clap::Args, Debug)]
pub struct ScheduleArgs {
    #[command(subcommand)]
    pub action: Option<ScheduleAction>,
}

#[derive(clap::Subcommand, Debug)]
pub enum ScheduleAction {
    /// Show this project's scheduled tasks, when each runs next and how its
    /// last run went (the default).
    List,
    /// Write an example `.phazeai/schedules.toml` to start from.
    Init,
    /// Turn the schedule on for this project, exactly as the file is now.
    /// Any later change to the file turns it off until you run this again.
    On {
        /// Don't ask; turn it on.
        #[arg(long, short)]
        yes: bool,
    },
    /// Turn the schedule off for this project.
    Off,
    /// Run one task now, whether or not it is due or the schedule is on.
    Run {
        /// The task's name, as `phazeai schedule list` shows it.
        name: String,
    },
    /// Keep running due tasks until stopped (Ctrl+C). Use this when the IDE
    /// isn't open, e.g. from a login item or a systemd user service.
    Watch {
        /// Seconds between checks.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(5..=3600))]
        every: u64,
    },
    /// Print a task's latest report (the newest of any task without a name).
    Log { name: Option<String> },
}

/// The project the schedule belongs to: the git top level of the current
/// directory, or the directory itself outside a repository (the same root a
/// `phazeai -p` run uses).
fn project_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("couldn't read the current directory")?;
    Ok(phazeai_core::worktree::repo_root(&cwd).unwrap_or(cwd))
}

pub async fn run(args: ScheduleArgs) -> Result<()> {
    let root = project_root()?;
    match args.action.unwrap_or(ScheduleAction::List) {
        ScheduleAction::List => list(&root),
        ScheduleAction::Init => init(&root),
        ScheduleAction::On { yes } => turn_on(&root, yes),
        ScheduleAction::Off => {
            schedule::disapprove(&root).context("couldn't save the setting")?;
            println!("Scheduled runs are off for this project.");
            Ok(())
        }
        ScheduleAction::Run { name } => {
            let schedule = load(&root)?;
            let Some(task) = schedule.get(&name).cloned() else {
                bail!("no task named \"{name}\" in {}", schedule::FILE);
            };
            let exe = std::env::current_exe().context("couldn't find the phazeai program")?;
            let stop = stop_on_ctrl_c();
            println!("Running {} now…", task.name);
            let outcome =
                tokio::task::spawn_blocking(move || schedule::run_task(&exe, &root, &task, &stop))
                    .await?;
            print_outcome(&outcome);
            match outcome.status {
                RunStatus::Done => Ok(()),
                RunStatus::AlreadyRunning => bail!("{name} is already running"),
                _ => bail!("the run didn't finish"),
            }
        }
        ScheduleAction::Watch { every } => watch(root, every).await,
        ScheduleAction::Log { name } => log(&root, name.as_deref()),
    }
}

fn load(root: &Path) -> Result<Schedule> {
    match Schedule::load(root) {
        Ok(Some(s)) => Ok(s),
        Ok(None) => bail!(
            "this project has no {}; make one with: phazeai schedule init",
            schedule::FILE
        ),
        Err(e) => bail!(e),
    }
}

fn approval_line(a: Approval) -> &'static str {
    match a {
        Approval::On => "Scheduled runs are on for this project.",
        Approval::Off => "Scheduled runs are off for this project. Turn them on with: phazeai schedule on",
        Approval::Changed => "The schedule file changed since it was turned on, so it is off. Look it over, then: phazeai schedule on",
        Approval::NoFile => "This project has no schedule file.",
    }
}

/// One line per task: name, when, what it may do, next run, last run.
fn describe_task(task: &Task, state: &StateFile) -> String {
    let rec = state.tasks.get(&task.name);
    let next = if !task.enabled {
        "turned off (enabled = false)".to_string()
    } else {
        match schedule::next_run(task, rec, Local::now()) {
            Some(t) => format!("next {}", t.format("%a %b %-d %H:%M")),
            None => "no upcoming run".into(),
        }
    };
    let last = match rec.and_then(|r| r.last_start.map(|s| (s, r.last_status.clone()))) {
        Some((at, status)) => format!(
            "; last {} ({})",
            at.with_timezone(&Local).format("%a %b %-d %H:%M"),
            status.unwrap_or_else(|| "running".into())
        ),
        None => String::new(),
    };
    format!(
        "  {:<20} {:<22} {:<38} {next}{last}",
        task.name,
        task.when.describe(),
        task.allow.describe(),
    )
}

fn list(root: &Path) -> Result<()> {
    let schedule = load(root)?;
    let state = schedule::load_state(root);
    println!("{}", approval_line(approval(root)));
    if schedule.tasks.is_empty() {
        println!("{} has no [[task]] entries yet.", schedule::FILE);
        return Ok(());
    }
    for task in &schedule.tasks {
        println!("{}", describe_task(task, &state));
    }
    Ok(())
}

fn init(root: &Path) -> Result<()> {
    let path = Schedule::path(root);
    if path.exists() {
        bail!("{} already exists", schedule::FILE);
    }
    std::fs::create_dir_all(path.parent().unwrap_or(root))?;
    std::fs::write(&path, schedule::EXAMPLE)?;
    println!(
        "Wrote {} with an example task (turned off).\nEdit it, then turn the schedule on with: phazeai schedule on",
        schedule::FILE
    );
    Ok(())
}

fn turn_on(root: &Path, yes: bool) -> Result<()> {
    let path = Schedule::path(root);
    // Read once: what is shown is exactly what is turned on.
    let bytes = std::fs::read(&path).with_context(|| {
        format!(
            "this project has no {}; make one with: phazeai schedule init",
            schedule::FILE
        )
    })?;
    let text = String::from_utf8(bytes.clone()).context("the schedule file isn't UTF-8")?;
    let schedule = Schedule::parse(&text).map_err(anyhow::Error::msg)?;
    if schedule.tasks.is_empty() {
        bail!("{} has no tasks to turn on", schedule::FILE);
    }
    println!("These tasks will run by themselves on this computer:\n");
    for t in &schedule.tasks {
        println!("  {}", t.describe());
        for line in t.prompt.lines() {
            println!("      {line}");
        }
    }
    println!();
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("nothing turned on: run `phazeai schedule on --yes` to confirm without a prompt");
        }
        print!("Turn these on? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Nothing turned on.");
            return Ok(());
        }
    }
    schedule::approve(root, &bytes).context("couldn't save the setting")?;
    // Start counting from now, so turning it on doesn't fire everything.
    let _ = schedule::start_counting(root, &schedule);
    println!(
        "Scheduled runs are on. They run while the IDE is open, or with: phazeai schedule watch"
    );
    Ok(())
}

fn stop_on_ctrl_c() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            flag.store(true, Ordering::Relaxed);
        }
    });
    stop
}

fn print_outcome(o: &schedule::RunOutcome) {
    println!("{}", o.summary());
    if let (Some(cost), true) = (o.cost_usd, o.input_tokens + o.output_tokens > 0) {
        println!("  cost ${cost:.4}");
    }
    if let Some(report) = &o.report {
        println!("  report: {}", report.display());
    }
}

async fn watch(root: PathBuf, every: u64) -> Result<()> {
    let exe = std::env::current_exe().context("couldn't find the phazeai program")?;
    let stop = stop_on_ctrl_c();
    println!(
        "Watching {} for due tasks every {every}s (Ctrl+C to stop).",
        root.display()
    );
    let mut last_note: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        let (exe2, root2, stop2) = (exe.clone(), root.clone(), stop.clone());
        let notes: Vec<String> = tokio::task::spawn_blocking(move || {
            let mut notes = Vec::new();
            schedule::run_due(&exe2, &root2, &stop2, |event| {
                let line = match event {
                    CheckEvent::NotOn(a) => approval_line(a).to_string(),
                    CheckEvent::Invalid(e) => format!("Can't run the schedule: {e}"),
                    CheckEvent::Skipped { task, slot } => format!(
                        "Skipped {task}'s run of {} (missed, catch_up = false).",
                        slot.with_timezone(&Local).format("%a %H:%M")
                    ),
                    CheckEvent::Started(name) => {
                        println!("{} starting {name}…", Local::now().format("%H:%M:%S"));
                        return;
                    }
                    CheckEvent::Finished(o) => {
                        print!("{} ", Local::now().format("%H:%M:%S"));
                        print_outcome(&o);
                        return;
                    }
                };
                notes.push(line);
            });
            notes
        })
        .await?;
        // A note that repeats every check (schedule off, file broken) is
        // printed once until it changes.
        for note in notes {
            if last_note.as_deref() != Some(note.as_str()) {
                println!("{note}");
                last_note = Some(note);
            }
        }
        for _ in 0..every {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    println!("Stopped watching.");
    Ok(())
}

fn log(root: &Path, name: Option<&str>) -> Result<()> {
    let report = match name {
        Some(n) => schedule::latest_report(root, n),
        None => {
            let schedule = load(root)?;
            schedule
                .tasks
                .iter()
                .filter_map(|t| schedule::latest_report(root, &t.name))
                .max_by_key(|p| p.file_name().map(|f| f.to_os_string()))
        }
    };
    let Some(report) = report else {
        bail!("no reports yet");
    };
    println!("{}\n", report.display());
    print!("{}", std::fs::read_to_string(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_file_is_a_valid_schedule() {
        let s = Schedule::parse(schedule::EXAMPLE).unwrap();
        assert_eq!(s.tasks.len(), 1);
        assert!(!s.tasks[0].enabled, "the example starts turned off");
        assert_eq!(s.tasks[0].when.describe(), "weekdays at 02:00");
    }

    #[test]
    fn a_listing_line_names_the_task_and_its_timing() {
        let s = Schedule::parse(schedule::EXAMPLE).unwrap();
        let line = describe_task(&s.tasks[0], &StateFile::default());
        assert!(line.contains("nightly-tests"), "{line}");
        assert!(line.contains("weekdays at 02:00"), "{line}");
        assert!(line.contains("turned off"), "{line}");
    }
}
