//! Scheduled agent runs in the IDE: while the IDE is open, a background
//! thread checks the open project's `.phazeai/schedules.toml` every half
//! minute and runs the tasks that are due (each one a `phazeai -p` child
//! process, see [`phazeai_core::schedule`]). Starts and results show as
//! notices; reports land in `.phazeai/schedule-runs/`.
//!
//! Nothing runs until the schedule is turned on for the project with the
//! command palette's "Scheduled Runs: Turn On", which shows every task and
//! what it may do first. A change to the file turns it off again.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use floem::ext_event::create_signal_from_channel;
use floem::reactive::{create_effect, SignalGet, SignalUpdate};
use phazeai_core::schedule::{self, Approval, CheckEvent, RunStatus, Schedule};

use super::show_toast;
use crate::domain_state::IdeState;

/// How often the open project's schedule is checked.
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// Start the background checker for the workspace (and follow Open Folder).
pub(super) fn install(state: &IdeState) {
    let toast = state.workbench.status_toast;
    let (note_tx, note_rx) = std::sync::mpsc::sync_channel::<String>(16);
    let notes = create_signal_from_channel(note_rx);
    create_effect(move |_| {
        if let Some(msg) = notes.get() {
            show_toast(toast, msg);
        }
    });
    let (root_tx, root_rx) = std::sync::mpsc::channel::<PathBuf>();
    let workspace = state.project.workspace_root;
    create_effect(move |_| {
        let _ = root_tx.send(workspace.get());
    });
    let cli = crate::panels::agents::find_cli(
        crate::panels::agents::exe_dir().as_deref(),
        std::env::var_os("PATH").as_deref(),
    );
    let _ = std::thread::Builder::new()
        .name("phazeai-schedule".into())
        .spawn(move || checker(root_rx, note_tx, cli));
}

fn checker(roots: Receiver<PathBuf>, notes: SyncSender<String>, cli: Option<PathBuf>) {
    // Nothing stops a run early: the IDE closing ends this thread with it,
    // and the run's own time limit bounds it.
    let stop = AtomicBool::new(false);
    let mut root: Option<PathBuf> = None;
    // Notices that would repeat every check are shown once per project.
    let mut told: HashSet<String> = HashSet::new();
    loop {
        match roots.recv_timeout(CHECK_EVERY) {
            Ok(r) => {
                root = Some(r);
                while let Ok(r) = roots.try_recv() {
                    root = Some(r);
                }
                told.clear();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(root) = root.as_deref() else {
            continue;
        };
        if !Schedule::path(root).exists() {
            continue;
        }
        let Some(cli) = cli.as_deref() else {
            let msg = "This project has scheduled runs, but they need the phazeai command-line program next to the IDE or on PATH.".to_string();
            if told.insert(msg.clone()) {
                let _ = notes.send(msg);
            }
            continue;
        };
        schedule::run_due(cli, root, &stop, |event| {
            if let Some((msg, once)) = notice(&event) {
                if !once || told.insert(msg.clone()) {
                    let _ = notes.send(msg);
                }
            }
        });
    }
}

/// The notice for a check event, and whether it should be shown only once
/// per project (it would otherwise repeat every check).
pub(crate) fn notice(event: &CheckEvent) -> Option<(String, bool)> {
    match event {
        CheckEvent::NotOn(Approval::Off) => Some((
            "This project has scheduled runs, but they're off. To turn them on: command palette → Scheduled Runs: Turn On".into(),
            true,
        )),
        CheckEvent::NotOn(Approval::Changed) => Some((
            "The schedule file changed, so scheduled runs are off until you look it over: command palette → Scheduled Runs: Turn On".into(),
            true,
        )),
        CheckEvent::NotOn(_) => None,
        CheckEvent::Invalid(e) => Some((format!("Scheduled runs can't start: {e}"), true)),
        CheckEvent::Skipped { task, .. } => Some((
            format!("Skipped a missed run of {task} (catch_up = false)."),
            false,
        )),
        CheckEvent::Started(name) => Some((format!("Scheduled run {name} started."), false)),
        CheckEvent::Finished(o) if o.status == RunStatus::AlreadyRunning => None,
        CheckEvent::Finished(o) => Some((
            format!(
                "{} Report: command palette → Scheduled Runs: Open Latest Report",
                o.summary()
            ),
            false,
        )),
    }
}

/// The question asked before turning a schedule on: every task, when it
/// runs, what it may do and what it is told to do.
pub(crate) fn confirm_text(schedule: &Schedule) -> String {
    let mut text =
        String::from("These tasks will run by themselves on this computer while Phaze is open:\n");
    for t in &schedule.tasks {
        text.push_str(&format!("\n• {}\n", t.describe()));
        let prompt: String = t.prompt.chars().take(240).collect();
        let more = if t.prompt.chars().count() > 240 {
            "…"
        } else {
            ""
        };
        text.push_str(&format!("   \"{}{more}\"\n", prompt.replace('\n', " ")));
    }
    text.push_str("\nTurn them on? A later change to the schedule file turns them off again.");
    text
}

fn root_of(s: &IdeState) -> PathBuf {
    s.project.workspace_root.get_untracked()
}

/// Open the schedule file, writing the example first when there is none.
/// Returns whether a new file was written.
fn open_schedule_file(s: &IdeState, root: &Path) -> Result<bool, String> {
    let path = Schedule::path(root);
    let mut wrote = false;
    if !path.exists() {
        std::fs::create_dir_all(path.parent().unwrap_or(root))
            .and_then(|_| std::fs::write(&path, schedule::EXAMPLE))
            .map_err(|e| format!("Couldn't write {}: {e}", schedule::FILE))?;
        wrote = true;
    }
    s.editor.open_file.set(Some(path));
    Ok(wrote)
}

/// Palette: "Scheduled Runs: Turn On".
pub(crate) fn turn_on(s: IdeState) {
    let toast = s.workbench.status_toast;
    let root = root_of(&s);
    let path = Schedule::path(&root);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => {
            match open_schedule_file(&s, &root) {
                Ok(_) => show_toast(
                    toast,
                    "Wrote an example schedule (turned off). Edit it, then run Scheduled Runs: Turn On again.",
                ),
                Err(e) => show_toast(toast, e),
            }
            return;
        }
    };
    let parsed = String::from_utf8(bytes.clone())
        .map_err(|_| format!("{} isn't UTF-8", schedule::FILE))
        .and_then(|text| Schedule::parse(&text));
    let schedule = match parsed {
        Ok(s) => s,
        Err(e) => {
            s.editor.open_file.set(Some(path));
            show_toast(toast, format!("Can't turn scheduled runs on: {e}"));
            return;
        }
    };
    if schedule.tasks.is_empty() {
        s.editor.open_file.set(Some(path));
        show_toast(toast, format!("{} has no tasks yet.", schedule::FILE));
        return;
    }
    let answer = rfd::MessageDialog::new()
        .set_title("Turn on scheduled runs?")
        .set_description(confirm_text(&schedule))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show();
    if answer != rfd::MessageDialogResult::Yes {
        show_toast(toast, "Scheduled runs: nothing turned on.");
        return;
    }
    // Exactly the bytes shown are turned on.
    match schedule::approve(&root, &bytes) {
        Ok(()) => {
            let _ = schedule::start_counting(&root, &schedule);
            let on = schedule.tasks.iter().filter(|t| t.enabled).count();
            show_toast(
                toast,
                format!(
                    "Scheduled runs on: {on} task{} will run while Phaze is open.",
                    if on == 1 { "" } else { "s" }
                ),
            );
        }
        Err(e) => show_toast(toast, format!("Couldn't save the setting: {e}")),
    }
}

/// Palette: "Scheduled Runs: Turn Off".
pub(crate) fn turn_off(s: IdeState) {
    let toast = s.workbench.status_toast;
    match schedule::disapprove(&root_of(&s)) {
        Ok(()) => show_toast(toast, "Scheduled runs are off for this project."),
        Err(e) => show_toast(toast, format!("Couldn't save the setting: {e}")),
    }
}

/// Palette: "Scheduled Runs: Edit Schedule".
pub(crate) fn edit(s: IdeState) {
    let toast = s.workbench.status_toast;
    match open_schedule_file(&s, &root_of(&s)) {
        Ok(true) => show_toast(
            toast,
            "Wrote an example schedule (turned off). Edit it, then run Scheduled Runs: Turn On.",
        ),
        Ok(false) => {}
        Err(e) => show_toast(toast, e),
    }
}

/// Palette: "Scheduled Runs: Open Latest Report".
pub(crate) fn open_latest_report(s: IdeState) {
    let root = root_of(&s);
    let latest = Schedule::load(&root)
        .ok()
        .flatten()
        .into_iter()
        .flat_map(|sch| sch.tasks)
        .filter_map(|t| schedule::latest_report(&root, &t.name))
        .max_by_key(|p| p.file_name().map(|f| f.to_os_string()));
    match latest {
        Some(path) => s.editor.open_file.set(Some(path)),
        None => show_toast(s.workbench.status_toast, "No scheduled-run reports yet."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phazeai_core::schedule::RunOutcome;

    #[test]
    fn the_question_shows_every_task_and_what_it_may_do() {
        let s = Schedule::parse(
            "[[task]]\nname = \"tests\"\nprompt = \"Run the tests.\\nSay what broke.\"\nat = \"02:00\"\nallow = \"all\"\n\n[[task]]\nname = \"todo\"\nprompt = \"List TODOs.\"\nevery = \"6h\"\nworktree = true\n",
        )
        .unwrap();
        let text = confirm_text(&s);
        assert!(
            text.contains("• tests: daily at 02:00, may change files and run any command"),
            "{text}"
        );
        assert!(
            text.contains("\"Run the tests. Say what broke.\""),
            "{text}"
        );
        assert!(
            text.contains("• todo: every 6h, read only, in its own worktree"),
            "{text}"
        );
    }

    #[test]
    fn notices_say_what_happened_and_repeat_only_news() {
        let (off, once) = notice(&CheckEvent::NotOn(Approval::Off)).unwrap();
        assert!(off.contains("Scheduled Runs: Turn On") && once);
        assert!(notice(&CheckEvent::NotOn(Approval::NoFile)).is_none());
        let (changed, once) = notice(&CheckEvent::NotOn(Approval::Changed)).unwrap();
        assert!(changed.contains("changed") && once);
        let (start, once) = notice(&CheckEvent::Started("tests".into())).unwrap();
        assert_eq!(start, "Scheduled run tests started.");
        assert!(!once);
        let mut o = RunOutcome::starting_now("tests", RunStatus::Done);
        o.answer = "All 12 tests pass.".into();
        let (done, _) = notice(&CheckEvent::Finished(o.clone())).unwrap();
        assert!(
            done.starts_with("Scheduled run tests done: All 12 tests pass."),
            "{done}"
        );
        o.status = RunStatus::AlreadyRunning;
        assert!(notice(&CheckEvent::Finished(o)).is_none());
    }
}
