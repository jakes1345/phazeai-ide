//! One background thread that writes config.toml, in the order the changes
//! were made.
//!
//! The UI changes settings from effects (editor preferences, the update
//! check's switch, the provider and model). Each change used to start its own
//! save thread; [`super::SETTINGS_WRITE_LOCK`] kept two saves from
//! interleaving but not from running in the wrong order, so a quick
//! "Claude → Groq → Claude" could leave Groq in the file. Here every change
//! goes into one queue, a single thread applies them in order (several queued
//! changes share one load and one save), and [`flush`] waits for the queue to
//! empty when the window closes.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Duration;

use phazeai_core::config::Settings;

/// A change to the settings, applied on the writer thread.
pub type Change<S> = Box<dyn FnOnce(&mut S) + Send>;

enum Job<S> {
    Change(Change<S>),
    /// Answered once every change queued before it has been saved.
    Flush(Sender<()>),
}

/// The sending half of a writer thread. `S` is `Settings` in the IDE; tests
/// use a stand-in with their own load and save.
pub struct Writer<S> {
    tx: Sender<Job<S>>,
}

impl<S: 'static> Writer<S> {
    /// Start the writer thread. `load` reads the file, `save` writes it; both
    /// run on the writer thread, under `lock` when one is given.
    pub fn start(
        load: impl Fn() -> S + Send + 'static,
        save: impl Fn(&S) + Send + 'static,
        lock: Option<&'static std::sync::Mutex<()>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<Job<S>>();
        std::thread::Builder::new()
            .name("phaze-settings-writer".into())
            .spawn(move || run(rx, load, save, lock))
            .expect("spawn settings writer");
        Self { tx }
    }

    /// Queue a change. It is applied after every change queued before it.
    pub fn queue(&self, change: impl FnOnce(&mut S) + Send + 'static) {
        let _ = self.tx.send(Job::Change(Box::new(change)));
    }

    /// Wait (at most `timeout`) until every change queued so far is saved.
    /// Returns false if the wait timed out or the writer is gone.
    pub fn flush(&self, timeout: Duration) -> bool {
        let (done_tx, done_rx) = mpsc::channel();
        if self.tx.send(Job::Flush(done_tx)).is_err() {
            return false;
        }
        done_rx.recv_timeout(timeout).is_ok()
    }
}

fn run<S>(
    rx: Receiver<Job<S>>,
    load: impl Fn() -> S,
    save: impl Fn(&S),
    lock: Option<&'static std::sync::Mutex<()>>,
) {
    while let Ok(first) = rx.recv() {
        // Take everything already waiting, so a burst of changes costs one
        // load and one save. Order is kept: changes apply as queued, and a
        // flush is answered only after the changes before it are saved.
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        let mut changes = Vec::new();
        let mut waiting = Vec::new();
        for job in batch {
            match job {
                Job::Change(c) => changes.push(c),
                Job::Flush(done) => waiting.push(done),
            }
        }
        if !changes.is_empty() {
            let _guard = lock.map(|l| l.lock().unwrap_or_else(|e| e.into_inner()));
            let mut settings = load();
            for change in changes {
                change(&mut settings);
            }
            save(&settings);
        }
        for done in waiting {
            let _ = done.send(());
        }
    }
}

fn global() -> &'static Writer<Settings> {
    static WRITER: OnceLock<Writer<Settings>> = OnceLock::new();
    WRITER.get_or_init(|| {
        Writer::start(
            Settings::load,
            |s: &Settings| {
                if let Err(e) = s.save() {
                    tracing::warn!("settings not saved: {e}");
                }
            },
            Some(&super::SETTINGS_WRITE_LOCK),
        )
    })
}

/// Queue a change to config.toml. Changes are saved in the order they are
/// queued, on one background thread; every setting the change leaves alone is
/// written back as it was loaded.
pub fn queue(change: impl FnOnce(&mut Settings) + Send + 'static) {
    global().queue(change);
}

/// Wait (up to two seconds) for queued settings changes to reach the file.
pub fn flush() {
    global().flush(Duration::from_secs(2));
}

#[cfg(test)]
mod tests {
    use super::Writer;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Shared<T> = Arc<Mutex<T>>;

    /// A "file" the writer loads from and saves to, with a count of saves.
    fn fake_file() -> (Shared<Vec<String>>, Shared<u32>, Writer<Vec<String>>) {
        let file = Arc::new(Mutex::new(Vec::<String>::new()));
        let saves = Arc::new(Mutex::new(0u32));
        let (load_file, save_file, save_count) = (file.clone(), file.clone(), saves.clone());
        let writer = Writer::start(
            move || load_file.lock().unwrap().clone(),
            move |s: &Vec<String>| {
                *save_file.lock().unwrap() = s.clone();
                *save_count.lock().unwrap() += 1;
            },
            None,
        );
        (file, saves, writer)
    }

    #[test]
    fn changes_land_in_the_order_they_were_made() {
        let (file, _, writer) = fake_file();
        for provider in ["claude", "groq", "openai", "claude"] {
            writer.queue(move |s: &mut Vec<String>| s.push(provider.to_string()));
        }
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(
            *file.lock().unwrap(),
            vec!["claude", "groq", "openai", "claude"]
        );
    }

    #[test]
    fn last_change_to_one_field_wins() {
        let file = Arc::new(Mutex::new(String::new()));
        let (load_file, save_file) = (file.clone(), file.clone());
        let writer = Writer::start(
            move || load_file.lock().unwrap().clone(),
            move |s: &String| *save_file.lock().unwrap() = s.clone(),
            None,
        );
        for i in 0..200 {
            writer.queue(move |s: &mut String| *s = format!("model-{i}"));
        }
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(*file.lock().unwrap(), "model-199");
    }

    #[test]
    fn flush_with_nothing_queued_returns_at_once_without_saving() {
        let (_, saves, writer) = fake_file();
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(*saves.lock().unwrap(), 0);
    }

    #[test]
    fn a_change_made_after_a_flush_is_saved_by_the_next_flush() {
        let (file, _, writer) = fake_file();
        writer.queue(|s: &mut Vec<String>| s.push("a".into()));
        assert!(writer.flush(Duration::from_secs(5)));
        writer.queue(|s: &mut Vec<String>| s.push("b".into()));
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(*file.lock().unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn changes_from_other_writers_of_the_file_are_kept() {
        // Something else (the Search or Local AI panel) changes the file
        // between two queued changes: the second load sees it.
        let (file, _, writer) = fake_file();
        writer.queue(|s: &mut Vec<String>| s.push("ours-1".into()));
        assert!(writer.flush(Duration::from_secs(5)));
        file.lock().unwrap().push("theirs".into());
        writer.queue(|s: &mut Vec<String>| s.push("ours-2".into()));
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(*file.lock().unwrap(), vec!["ours-1", "theirs", "ours-2"]);
    }
}
