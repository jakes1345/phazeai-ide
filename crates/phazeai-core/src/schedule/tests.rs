use super::state::{approval_in, approve_in, disapprove_in};
use super::*;
use chrono::FixedOffset;
use std::sync::atomic::AtomicBool;

fn tz() -> FixedOffset {
    // A zone off UTC, so local and UTC days differ near midnight.
    FixedOffset::west_opt(6 * 3600).unwrap()
}

fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<FixedOffset> {
    tz().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
}

fn one(text: &str) -> Task {
    Schedule::parse(text).unwrap().tasks.remove(0)
}

const EXAMPLE: &str = r#"
[[task]]
name = "nightly-tests"
prompt = "Run the tests and say what broke."
at = "02:00"
days = ["weekdays"]
allow = "all"

[[task]]
name = "todo_sweep"
prompt = "List new TODOs."
every = "1h30m"
worktree = true
catch_up = false
timeout_minutes = 5
enabled = false
"#;

#[test]
fn parses_a_schedule() {
    let s = Schedule::parse(EXAMPLE).unwrap();
    assert_eq!(s.tasks.len(), 2);
    let a = &s.tasks[0];
    assert_eq!(a.name, "nightly-tests");
    assert_eq!(a.allow, Allow::All);
    assert!(a.enabled && a.catch_up && !a.worktree);
    assert_eq!(a.timeout, DEFAULT_TIMEOUT);
    assert_eq!(
        a.when,
        When::Daily {
            at: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
            days: WEEKDAYS.to_vec()
        }
    );
    assert_eq!(a.when.describe(), "weekdays at 02:00");
    let b = &s.tasks[1];
    assert_eq!(b.allow, Allow::Read, "read is the default");
    assert_eq!(b.when, When::Every(StdDuration::from_secs(5400)));
    assert_eq!(b.when.describe(), "every 1h30m");
    assert!(b.worktree && !b.catch_up && !b.enabled);
    assert_eq!(b.timeout, StdDuration::from_secs(300));
    assert_eq!(b.worktree_name(), "sched-todo_sweep");
    assert_eq!(Schedule::parse("").unwrap().tasks.len(), 0);
}

#[test]
fn rejects_mistakes_and_names_the_task() {
    let cases = [
        ("[[task]]\nprompt = \"x\"\nat = \"02:00\"", "needs a name"),
        ("[[task]]\nname = \"a b\"\nprompt = \"x\"\nat = \"02:00\"", "letters, digits"),
        ("[[task]]\nname = \"a\"\nat = \"02:00\"", "needs a prompt"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"", "needs `at"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\nevery = \"1h\"", "not both"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"25:00\"", "24-hour"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"noon\"", "24-hour"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nevery = \"4m\"", "at least 5m"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nevery = \"6 hours\"", "isn't a duration"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nevery = \"6\"", "isn't a duration"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nevery = \"1h\"\ndays = [\"mon\"]", "goes with `at`"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\ndays = [\"funday\"]", "funday"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\ndays = []", "empty"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\nallow = \"root\"", "read, edit or all"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\ntimeout_minutes = 0", "at least 1"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\ntimeout_minutes = 9999", "at most"),
        ("[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\nwhen = \"now\"", "unknown field"),
        (
            "[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"1:00\"\n[[task]]\nname = \"a\"\nprompt = \"y\"\nat = \"2:00\"",
            "two tasks are named \"a\"",
        ),
    ];
    for (text, want) in cases {
        let err = Schedule::parse(text).expect_err(text);
        assert!(err.contains(want), "{text:?} gave {err:?}, wanted {want:?}");
        assert!(err.starts_with(FILE), "{err}");
    }
    let err = Schedule::parse("[[task]]\nname = \"late\"\nprompt = \"x\"\nat = \"9\"").unwrap_err();
    assert!(err.contains("task \"late\""), "{err}");
}

#[test]
fn durations_and_days() {
    assert_eq!(parse_duration("30m").unwrap(), StdDuration::from_secs(1800));
    assert_eq!(
        parse_duration("2d").unwrap(),
        StdDuration::from_secs(172_800)
    );
    assert_eq!(
        parse_duration("1h 15m").unwrap(),
        StdDuration::from_secs(4500)
    );
    assert_eq!(format_duration(StdDuration::from_secs(90_061)), "1d1h1m1s");
    assert_eq!(format_duration(StdDuration::ZERO), "0s");
    let days = parse_days(&[
        "fri".into(),
        "weekends".into(),
        "Monday".into(),
        "sat".into(),
    ])
    .unwrap();
    assert_eq!(
        days,
        vec![Weekday::Mon, Weekday::Fri, Weekday::Sat, Weekday::Sun]
    );
    let w = When::Daily {
        at: NaiveTime::from_hms_opt(7, 5, 0).unwrap(),
        days: days.clone(),
    };
    assert_eq!(w.describe(), "Mon, Fri, Sat, Sun at 07:05");
}

#[test]
fn daily_slots_follow_the_listed_days() {
    let w = When::Daily {
        at: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
        days: WEEKDAYS.to_vec(),
    };
    // Sunday 2026-12-13, 10:00: the last weekday slot was Friday 02:00.
    let sun = at(2026, 12, 13, 10, 0);
    assert_eq!(sun.weekday(), Weekday::Sun);
    assert_eq!(w.latest_slot(&sun), Some(at(2026, 12, 11, 2, 0)));
    assert_eq!(w.next_slot(&sun), Some(at(2026, 12, 14, 2, 0)));
    // Exactly at a slot: it is the latest, and the next is the day after.
    let mon = at(2026, 12, 14, 2, 0);
    assert_eq!(w.latest_slot(&mon), Some(mon));
    assert_eq!(w.next_slot(&mon), Some(at(2026, 12, 15, 2, 0)));
    // Every day.
    let daily = When::Daily {
        at: NaiveTime::from_hms_opt(23, 30, 0).unwrap(),
        days: vec![],
    };
    assert_eq!(daily.latest_slot(&sun), Some(at(2026, 12, 12, 23, 30)));
    assert_eq!(daily.next_slot(&sun), Some(at(2026, 12, 13, 23, 30)));
    assert_eq!(When::Every(MIN_EVERY).latest_slot(&sun), None);
}

fn state_since(since: DateTime<FixedOffset>) -> TaskState {
    TaskState::new(since.with_timezone(&Utc))
}

#[test]
fn a_new_task_waits_for_its_first_slot() {
    let t = one("[[task]]\nname = \"n\"\nprompt = \"x\"\nat = \"02:00\"");
    let now = at(2026, 12, 13, 15, 0);
    // No record yet: counts from now, so this morning's 02:00 isn't "missed".
    assert_eq!(
        due(&t, None, &now),
        Due::Later(at(2026, 12, 14, 2, 0).with_timezone(&Utc))
    );
    let every = one("[[task]]\nname = \"e\"\nprompt = \"x\"\nevery = \"6h\"");
    assert_eq!(
        due(&every, None, &now),
        Due::Later(at(2026, 12, 13, 21, 0).with_timezone(&Utc))
    );
}

#[test]
fn due_when_a_slot_passed_since_the_last_run() {
    let t = one("[[task]]\nname = \"n\"\nprompt = \"x\"\nat = \"02:00\"");
    let mut s = state_since(at(2026, 12, 10, 12, 0));
    s.last_start = Some(at(2026, 12, 12, 2, 0).with_timezone(&Utc));
    // 02:01 on the 13th: today's slot is due.
    let now = at(2026, 12, 13, 2, 1);
    assert_eq!(
        due(&t, Some(&s), &now),
        Due::Now {
            slot: at(2026, 12, 13, 2, 0).with_timezone(&Utc)
        }
    );
    // After it ran, the next is tomorrow.
    s.last_start = Some(now.with_timezone(&Utc));
    assert_eq!(
        due(&t, Some(&s), &at(2026, 12, 13, 9, 0)),
        Due::Later(at(2026, 12, 14, 2, 0).with_timezone(&Utc))
    );
    // Computer off for three days: one catch-up run, not three.
    let off = at(2026, 12, 16, 18, 0);
    assert_eq!(
        due(&t, Some(&s), &off),
        Due::Now {
            slot: at(2026, 12, 16, 2, 0).with_timezone(&Utc)
        }
    );
}

#[test]
fn a_late_run_is_skipped_without_catch_up() {
    let t = one("[[task]]\nname = \"n\"\nprompt = \"x\"\nat = \"02:00\"\ncatch_up = false");
    let mut s = state_since(at(2026, 12, 12, 12, 0));
    // Within the grace period it still runs.
    assert!(matches!(
        due(&t, Some(&s), &at(2026, 12, 13, 2, 10)),
        Due::Now { .. }
    ));
    let slot = at(2026, 12, 13, 2, 0).with_timezone(&Utc);
    assert_eq!(
        due(&t, Some(&s), &at(2026, 12, 13, 8, 0)),
        Due::Missed { slot }
    );
    // Once the skip is recorded, it waits for tomorrow.
    s.last_skipped = Some(slot);
    assert_eq!(
        due(&t, Some(&s), &at(2026, 12, 13, 8, 0)),
        Due::Later(at(2026, 12, 14, 2, 0).with_timezone(&Utc))
    );
}

#[test]
fn every_counts_from_the_last_start_and_off_is_off() {
    let t = one("[[task]]\nname = \"e\"\nprompt = \"x\"\nevery = \"30m\"");
    let mut s = state_since(at(2026, 12, 13, 8, 0));
    s.last_start = Some(at(2026, 12, 13, 9, 0).with_timezone(&Utc));
    assert_eq!(
        due(&t, Some(&s), &at(2026, 12, 13, 9, 29)),
        Due::Later(at(2026, 12, 13, 9, 30).with_timezone(&Utc))
    );
    assert!(matches!(
        due(&t, Some(&s), &at(2026, 12, 13, 14, 0)),
        Due::Now { .. }
    ));
    let off = one("[[task]]\nname = \"e\"\nprompt = \"x\"\nevery = \"30m\"\nenabled = false");
    assert_eq!(due(&off, Some(&s), &at(2026, 12, 13, 14, 0)), Due::Off);
}

#[test]
fn state_tracks_tasks_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = Utc::now();
    let s = Schedule::parse(EXAMPLE).unwrap();
    let state = StateFile::sync(root, &s, now).unwrap();
    assert_eq!(state.tasks.len(), 2);
    assert_eq!(state.tasks["nightly-tests"].since, now);
    // The runs folder keeps itself out of git.
    let ignore = std::fs::read_to_string(root.join(RUNS_DIR).join(".gitignore")).unwrap();
    assert!(ignore.lines().any(|l| l == "*"));
    // A later sync keeps the records; a task removed from the file is dropped.
    let one_task = Schedule {
        tasks: vec![s.tasks[0].clone()],
    };
    let later = now + Duration::hours(1);
    let state = StateFile::sync(root, &one_task, later).unwrap();
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks["nightly-tests"].since, now);
    assert_eq!(load_state(root), state);
    // A skip moves the baseline.
    let slot = later + Duration::hours(1);
    record_skip(root, "nightly-tests", slot).unwrap();
    assert_eq!(load_state(root).tasks["nightly-tests"].baseline(), slot);
    // A broken state file reads as empty instead of failing.
    std::fs::write(root.join(RUNS_DIR).join("state.json"), "{not json").unwrap();
    assert!(load_state(root).tasks.is_empty());
}

#[test]
fn a_running_task_is_not_started_twice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = one("[[task]]\nname = \"n\"\nprompt = \"x\"\nat = \"02:00\"");
    let first = RunLock::acquire(root, &t).unwrap().expect("free");
    assert!(RunLock::is_held(root, &t));
    assert!(RunLock::acquire(root, &t).unwrap().is_none());
    drop(first);
    assert!(!RunLock::is_held(root, &t));
    let again = RunLock::acquire(root, &t).unwrap();
    assert!(again.is_some());
}

#[cfg(unix)]
#[test]
fn a_lock_left_by_a_dead_process_is_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = one("[[task]]\nname = \"n\"\nprompt = \"x\"\nat = \"02:00\"");
    let lock = report_dir(root, "n").join("running.lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    // A process that has exited: spawn and reap one, then use its pid.
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    std::fs::write(&lock, format!("{pid} {}\n", Utc::now().to_rfc3339())).unwrap();
    assert!(!RunLock::is_held(root, &t));
    assert!(RunLock::acquire(root, &t).unwrap().is_some());
    // One held by a live process (this test) is respected.
    std::fs::write(
        &lock,
        format!("{} {}\n", std::process::id(), Utc::now().to_rfc3339()),
    )
    .unwrap();
    assert!(RunLock::is_held(root, &t));
    // ...unless it is far older than the task's time limit.
    let old = Utc::now() - Duration::hours(3);
    std::fs::write(
        &lock,
        format!("{} {}\n", std::process::id(), old.to_rfc3339()),
    )
    .unwrap();
    assert!(!RunLock::is_held(root, &t));
}

#[test]
fn the_schedule_runs_only_as_turned_on() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join(".phazeai")).unwrap();
    let store = dir.path().join("config").join("schedule-approvals.json");
    assert_eq!(approval_in(&store, &root), Approval::NoFile);
    std::fs::write(root.join(FILE), EXAMPLE).unwrap();
    assert_eq!(approval_in(&store, &root), Approval::Off);
    approve_in(&store, &root, EXAMPLE.as_bytes()).unwrap();
    assert_eq!(approval_in(&store, &root), Approval::On);
    // Any change (a pull, an agent's edit) turns it off until looked at again.
    std::fs::write(root.join(FILE), format!("{EXAMPLE}\n# allow = \"all\"\n")).unwrap();
    assert_eq!(approval_in(&store, &root), Approval::Changed);
    // Approving bytes other than the file's doesn't turn the file on.
    approve_in(&store, &root, EXAMPLE.as_bytes()).unwrap();
    assert_eq!(approval_in(&store, &root), Approval::Changed);
    std::fs::write(root.join(FILE), EXAMPLE).unwrap();
    assert_eq!(approval_in(&store, &root), Approval::On);
    disapprove_in(&store, &root).unwrap();
    assert_eq!(approval_in(&store, &root), Approval::Off);
    assert_eq!(file_hash(b"abc").len(), 64);
}

#[test]
fn reads_the_result_object() {
    let out = "warning: something\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"All good.\\nDetails\",\"model\":\"m\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":1,\"output_tokens\":7},\"total_cost_usd\":0.25,\"permission_denials\":[{\"call\":\"bash: cargo test\",\"needs\":\"--allow all\"}]}\n";
    let v = run::parse_result(out).unwrap();
    let mut o = RunOutcome {
        task: "t".into(),
        started: Local::now(),
        seconds: 1.0,
        status: RunStatus::Failed,
        answer: String::new(),
        error: None,
        cost_usd: None,
        input_tokens: 0,
        output_tokens: 0,
        model: String::new(),
        denials: vec![],
        report: None,
    };
    run::apply_result(&mut o, &v);
    assert_eq!(o.status, RunStatus::Done);
    assert_eq!(o.answer, "All good.\nDetails");
    assert_eq!(o.input_tokens, 16);
    assert_eq!(o.output_tokens, 7);
    assert_eq!(o.cost_usd, Some(0.25));
    assert_eq!(o.denials, vec!["bash: cargo test (needs --allow all)"]);
    assert_eq!(
        o.summary(),
        "Scheduled run t done: All good. (1 step not allowed)"
    );
    // Pretty-printed output parses too; other JSON doesn't count.
    let pretty = serde_json::to_string_pretty(&v).unwrap();
    assert!(run::parse_result(&pretty).is_some());
    assert!(run::parse_result("{\"type\":\"assistant\"}").is_none());
    assert!(run::parse_result("").is_none());

    let t = one("[[task]]\nname = \"t\"\nprompt = \"Check it.\"\nat = \"02:00\"\nworktree = true");
    let report = run::report_text(&t, &o, "");
    assert!(report.starts_with("# Scheduled run: t\n"), "{report}");
    assert!(report.contains("- **Result:** done"));
    assert!(report.contains("- **Cost:** $0.2500"));
    assert!(report.contains("## Answer\n\nAll good."));
    assert!(report.contains("## Steps it wasn't allowed to take"));
    assert!(report.contains("phazeai worktree merge sched-t"));
    assert!(report.contains("## Task\n\nCheck it."));
}

/// A stand-in for the `phazeai` program: records its arguments and prints a
/// result object, or sleeps when the prompt says so.
#[cfg(unix)]
fn fake_cli(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("phazeai");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" > "$(dirname "$0")/args.txt"
pwd > "$(dirname "$0")/cwd.txt"
echo "$PHAZEAI_SCHEDULED_TASK" > "$(dirname "$0")/env.txt"
case "$2" in
  *sleep*) sleep 30 ;;
  *fail*) echo "no API key" >&2; echo '{"type":"result","subtype":"error","is_error":true,"result":"","error":"no API key set"}'; exit 1 ;;
  *garbage*) echo "crashed" >&2; exit 3 ;;
esac
echo "progress line" >&2
echo '{"type":"result","subtype":"success","is_error":false,"result":"Tests pass.","model":"fake","usage":{"input_tokens":3,"output_tokens":2},"total_cost_usd":null,"permission_denials":[]}'
"#;
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn runs_a_task_and_writes_its_report() {
    let tools = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let cli = fake_cli(tools.path());
    let t = one(
        "[[task]]\nname = \"tests\"\nprompt = \"Run the tests.\"\nat = \"02:00\"\nallow = \"edit\"",
    );
    let stop = AtomicBool::new(false);
    let o = run_task(&cli, &root, &t, &stop);
    assert_eq!(o.status, RunStatus::Done, "{o:?}");
    assert_eq!(o.answer, "Tests pass.");
    assert_eq!(o.cost_usd, None);
    let args = std::fs::read_to_string(tools.path().join("args.txt")).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "-p",
            "Run the tests.",
            "--allow",
            "edit",
            "--output-format",
            "json"
        ]
    );
    let cwd = std::fs::read_to_string(tools.path().join("cwd.txt")).unwrap();
    assert_eq!(Path::new(cwd.trim()).canonicalize().unwrap(), root);
    let env = std::fs::read_to_string(tools.path().join("env.txt")).unwrap();
    assert_eq!(env.trim(), "tests");

    let report = o.report.clone().expect("a report");
    assert_eq!(latest_report(&root, "tests"), Some(report.clone()));
    let text = std::fs::read_to_string(&report).unwrap();
    assert!(text.contains("## Answer\n\nTests pass."), "{text}");
    assert!(text.contains("- **Cost:** not priced"), "{text}");
    // Only the report is left behind, and the lock is released.
    let left: Vec<_> = std::fs::read_dir(report_dir(&root, "tests"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(!RunLock::is_held(&root, &t));
    let state = load_state(&root);
    let rec = &state.tasks["tests"];
    assert_eq!(rec.last_status.as_deref(), Some("done"));
    assert!(rec.last_start.is_some() && rec.last_end.is_some());
    assert_eq!(
        rec.last_report.as_deref().map(Path::new),
        report.strip_prefix(&root).ok()
    );

    // A worktree task asks for its own worktree.
    let wt = one("[[task]]\nname = \"w\"\nprompt = \"x\"\nevery = \"1h\"\nworktree = true");
    run_task(&cli, &root, &wt, &stop);
    let args = std::fs::read_to_string(tools.path().join("args.txt")).unwrap();
    assert!(args.ends_with("--worktree\nsched-w\n"), "{args}");
}

#[cfg(unix)]
#[test]
fn failed_crashed_and_missing_runs_are_reported() {
    let tools = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let cli = fake_cli(tools.path());
    let stop = AtomicBool::new(false);

    let t = one("[[task]]\nname = \"f\"\nprompt = \"fail please\"\nat = \"02:00\"");
    let o = run_task(&cli, root, &t, &stop);
    assert_eq!(o.status, RunStatus::Failed);
    assert_eq!(o.error.as_deref(), Some("no API key set"));
    let text = std::fs::read_to_string(o.report.unwrap()).unwrap();
    assert!(
        text.contains("## What went wrong\n\nno API key set"),
        "{text}"
    );
    assert!(
        text.contains("no API key\n"),
        "the log tail is kept: {text}"
    );

    let g = one("[[task]]\nname = \"g\"\nprompt = \"garbage\"\nat = \"02:00\"");
    let o = run_task(&cli, root, &g, &stop);
    assert_eq!(o.status, RunStatus::Failed);
    assert!(o.error.unwrap().contains("without a result"));

    let o = run_task(&tools.path().join("no-such-program"), root, &g, &stop);
    assert_eq!(o.status, RunStatus::CouldNotStart);
    assert!(o.report.is_some());
    assert_eq!(
        load_state(root).tasks["g"].last_status.as_deref(),
        Some("couldn't start")
    );
}

#[cfg(unix)]
#[test]
fn a_run_past_its_time_limit_is_stopped() {
    let tools = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let cli = fake_cli(tools.path());
    let mut t = one("[[task]]\nname = \"slow\"\nprompt = \"sleep\"\nat = \"02:00\"");
    t.timeout = StdDuration::from_millis(500);
    let stop = AtomicBool::new(false);
    let clock = std::time::Instant::now();
    let o = run_task(&cli, project.path(), &t, &stop);
    assert_eq!(o.status, RunStatus::TimedOut);
    assert!(
        clock.elapsed() < StdDuration::from_secs(10),
        "{:?}",
        clock.elapsed()
    );
    // Stopping from outside works the same way.
    t.timeout = DEFAULT_TIMEOUT;
    let stop = AtomicBool::new(true);
    let o = run_task(&cli, project.path(), &t, &stop);
    assert_eq!(o.status, RunStatus::Stopped);
}

#[cfg(unix)]
#[test]
fn a_check_runs_what_is_due_once() {
    let tools = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let cli = fake_cli(tools.path());
    std::fs::create_dir_all(root.join(".phazeai")).unwrap();
    std::fs::write(
        root.join(FILE),
        "[[task]]\nname = \"a\"\nprompt = \"x\"\nat = \"02:00\"\n\n[[task]]\nname = \"b\"\nprompt = \"y\"\nat = \"02:00\"\ncatch_up = false\n",
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let check = |approval, now: DateTime<FixedOffset>| {
        let mut events = Vec::new();
        run_due_with(&cli, root, approval, now, &stop, |e| events.push(e));
        events
    };
    // Not turned on: nothing runs, and the caller hears why.
    let ev = check(Approval::Changed, at(2026, 12, 13, 1, 0));
    assert!(
        matches!(&ev[..], [CheckEvent::NotOn(Approval::Changed)]),
        "{ev:?}"
    );
    assert!(!root.join(RUNS_DIR).exists());
    // First check at 01:00 records both tasks; nothing is due yet.
    assert!(check(Approval::On, at(2026, 12, 13, 1, 0)).is_empty());
    // 06:00: "a" catches up, "b" (no catch-up) is skipped.
    let ev = check(Approval::On, at(2026, 12, 13, 6, 0));
    let kinds: Vec<String> = ev
        .iter()
        .map(|e| match e {
            CheckEvent::Started(n) => format!("start {n}"),
            CheckEvent::Finished(o) => format!("end {} {}", o.task, o.status.word()),
            CheckEvent::Skipped { task, .. } => format!("skip {task}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds, ["start a", "end a done", "skip b"]);
    // A broken file is reported, not run.
    std::fs::write(root.join(FILE), "[[task]]\nname = 1").unwrap();
    let ev = check(Approval::On, at(2026, 12, 14, 6, 0));
    assert!(matches!(&ev[..], [CheckEvent::Invalid(_)]), "{ev:?}");
}

#[cfg(unix)]
#[test]
fn a_run_outliving_its_checker_still_holds_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = one("[[task]]\nname = \"n\"\nprompt = \"x\"\nat = \"02:00\"");
    let lock = report_dir(root, "n").join("running.lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    // The checker (a process that has exited) is gone; the run it started
    // (a live child) goes on.
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let gone_pid = gone.id();
    gone.wait().unwrap();
    let mut run = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    std::fs::write(
        &lock,
        format!("{gone_pid} {} {}\n", Utc::now().to_rfc3339(), run.id()),
    )
    .unwrap();
    assert!(RunLock::is_held(root, &t));
    assert!(RunLock::acquire(root, &t).unwrap().is_none());
    run.kill().unwrap();
    run.wait().unwrap();
    assert!(!RunLock::is_held(root, &t));
}

#[test]
fn a_run_left_without_a_report_gets_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = one("[[task]]\nname = \"n\"\nprompt = \"Check.\"\nat = \"02:00\"");
    let runs = report_dir(root, "n");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(
        runs.join("20261213-020000.out.json"),
        "{\"type\":\"result\",\"is_error\":false,\"result\":\"Fine.\"}\n",
    )
    .unwrap();
    std::fs::write(runs.join("20261213-020000.log"), "progress\n").unwrap();
    std::fs::write(runs.join("20261214-020000.out.json"), "").unwrap();
    recover_unreported(root, &t);
    let done = std::fs::read_to_string(runs.join("20261213-020000.md")).unwrap();
    assert!(done.contains("## Answer\n\nFine."), "{done}");
    assert!(done.contains("closed"), "{done}");
    let cut = std::fs::read_to_string(runs.join("20261214-020000.md")).unwrap();
    assert!(cut.contains("left no result"), "{cut}");
    let left: Vec<String> = std::fs::read_dir(&runs)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with(".md"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(
        latest_report(root, "n"),
        Some(runs.join("20261214-020000.md"))
    );
}
