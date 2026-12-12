//! What a run changed in a git work tree by any means, not only through the
//! agent's file tools: a command it ran, a formatter, a file it deleted, a
//! commit it made. [`Snapshot::take`] before the run, [`Snapshot::changes`]
//! after it.
//!
//! Files are compared by their git object ids, so a file that was already
//! changed before the run and was left alone is not reported, and neither is
//! a file the run committed without changing it. Ignored files (build output
//! and the like) are not looked at.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// Content kept for showing a change. A larger file is compared by its
/// object id alone.
pub const KEEP_BYTES: u64 = 256 * 1024;
/// The most content kept, in all, for files already changed before the run.
const KEEP_TOTAL: u64 = 16 * 1024 * 1024;
/// Above this many paths, `ls-tree` lists the whole tree instead of taking
/// them as arguments.
const MAX_PATHSPECS: usize = 200;

/// A file's content on one side of a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// No file there.
    Absent,
    Bytes(Vec<u8>),
    /// A file too large to keep for showing.
    NotKept,
}

impl Content {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Content::Bytes(b) => Some(b),
            _ => None,
        }
    }
}

/// A file that differs between the snapshot and now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeChange {
    /// Absolute: the work tree's top folder joined with git's path.
    pub path: PathBuf,
    pub before: Content,
    pub after: Content,
}

/// A git work tree's state at one moment, as far as it differs from `HEAD`.
#[derive(Debug)]
pub struct Snapshot {
    top: PathBuf,
    head: Option<String>,
    /// Files that differed from `HEAD`, by git path: object id (`None`: no
    /// file) and content.
    dirty: HashMap<String, (Option<String>, Content)>,
}

impl Snapshot {
    /// The state of the work tree holding `dir`, or `None` when `dir` is not
    /// in one (or git can't be run).
    pub fn take(dir: &Path) -> Option<Self> {
        let top = toplevel(dir)?;
        let head = head(&top);
        let paths = status_paths(&top)?;
        let ids = object_ids(&top, &paths)?;
        let mut kept = 0u64;
        let dirty = paths
            .into_iter()
            .zip(ids)
            .map(|(path, id)| {
                let content = match &id {
                    None => Content::Absent,
                    Some(_) => {
                        let full = top.join(&path);
                        let size = std::fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
                        if size <= KEEP_BYTES && kept + size <= KEEP_TOTAL {
                            kept += size;
                            read(&full)
                        } else {
                            Content::NotKept
                        }
                    }
                };
                (path, (id, content))
            })
            .collect();
        Some(Self { top, head, dirty })
    }

    /// The work tree's top folder.
    pub fn top(&self) -> &Path {
        &self.top
    }

    /// Every file that differs now from when the snapshot was taken, in path
    /// order. Empty if git can no longer be asked.
    pub fn changes(&self) -> Vec<TreeChange> {
        self.try_changes().unwrap_or_default()
    }

    fn try_changes(&self) -> Option<Vec<TreeChange>> {
        let top = &self.top;
        let head = head(top);
        let mut candidates: BTreeSet<String> = self.dirty.keys().cloned().collect();
        candidates.extend(status_paths(top)?);
        // A commit made since: what it changed is clean now but may differ.
        if head != self.head {
            if let Some(new) = &head {
                let listed = match &self.head {
                    Some(old) => git(
                        top,
                        &["diff", "--name-only", "-z", "--no-renames", old, new, "--"],
                    )?,
                    None => git(top, &["ls-tree", "-r", "-z", "--name-only", new])?,
                };
                candidates.extend(nul_fields(&listed).map(str::to_string));
            }
        }
        let candidates: Vec<String> = candidates.into_iter().collect();
        let now = object_ids(top, &candidates)?;

        // What a file not changed before the run held: its blob in HEAD.
        let clean: Vec<String> = candidates
            .iter()
            .filter(|p| !self.dirty.contains_key(*p))
            .cloned()
            .collect();
        let at_head = match &self.head {
            Some(head) if !clean.is_empty() => blob_ids(top, head, &clean)?,
            _ => HashMap::new(),
        };

        let mut out = Vec::new();
        for (path, now) in candidates.iter().zip(now) {
            // Changed before the run: the snapshot kept it (or knows it was
            // gone). Clean: it was HEAD's blob.
            let (was, kept) = match self.dirty.get(path) {
                Some((id, content)) => (id.clone(), Some(content.clone())),
                None => (at_head.get(path).cloned(), None),
            };
            if was == now {
                continue;
            }
            let full = top.join(path);
            let before = kept.unwrap_or_else(|| match &was {
                None => Content::Absent,
                Some(id) => blob_content(top, id),
            });
            let after = match now {
                None => Content::Absent,
                Some(_) => read(&full),
            };
            out.push(TreeChange {
                path: full,
                before,
                after,
            });
        }
        Some(out)
    }
}

/// Run git in `top`; its output, or `None` if it failed.
fn git(top: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = crate::process::std_command("git")
        .args(args)
        .current_dir(top)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Run git in `top` with `input` on its standard input.
fn git_with_input(top: &Path, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut child = crate::process::std_command("git")
        .args(args)
        .current_dir(top)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let input = input.to_vec();
    // Written from its own thread so a full output pipe can't stall both.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().ok()?;
    writer.join().ok()?.ok()?;
    out.status.success().then_some(out.stdout)
}

fn toplevel(dir: &Path) -> Option<PathBuf> {
    let out = git(dir, &["rev-parse", "--show-toplevel"])?;
    let top = String::from_utf8(out).ok()?;
    let top = top.trim_end_matches(['\n', '\r']);
    (!top.is_empty()).then(|| PathBuf::from(top))
}

fn head(top: &Path) -> Option<String> {
    let out = git(top, &["rev-parse", "--verify", "-q", "HEAD"])?;
    let id = String::from_utf8(out).ok()?.trim().to_string();
    (!id.is_empty()).then_some(id)
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &str> {
    bytes
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .filter_map(|f| std::str::from_utf8(f).ok())
}

/// The files that differ from `HEAD` (or are untracked and not ignored).
fn status_paths(top: &Path) -> Option<Vec<String>> {
    let out = git(
        top,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
    )?;
    // Each entry is "XY path"; without renames there is no second path.
    Some(
        nul_fields(&out)
            .filter_map(|entry| entry.get(3..))
            .map(str::to_string)
            .collect(),
    )
}

/// The git object id of each path's content in the work tree, in order;
/// `None` where there is no file (or a folder, such as a submodule).
fn object_ids(top: &Path, paths: &[String]) -> Option<Vec<Option<String>>> {
    enum Kind {
        None,
        File,
        Link(Vec<u8>),
    }
    let kinds: Vec<Kind> = paths
        .iter()
        .map(|p| {
            let full = top.join(p);
            match std::fs::symlink_metadata(&full) {
                Ok(m) if m.file_type().is_symlink() => std::fs::read_link(&full)
                    .map(|t| Kind::Link(t.as_os_str().as_encoded_bytes().to_vec()))
                    .unwrap_or(Kind::None),
                // A path with a newline can't go through --stdin-paths.
                Ok(m) if m.is_file() && !p.contains('\n') => Kind::File,
                _ => Kind::None,
            }
        })
        .collect();

    let files: Vec<&str> = paths
        .iter()
        .zip(&kinds)
        .filter(|(_, k)| matches!(k, Kind::File))
        .map(|(p, _)| p.as_str())
        .collect();
    let mut file_ids = if files.is_empty() {
        Vec::new()
    } else {
        let input = files.join("\n") + "\n";
        let out = git_with_input(top, &["hash-object", "--stdin-paths"], input.as_bytes())?;
        String::from_utf8(out)
            .ok()?
            .lines()
            .map(str::to_string)
            .collect()
    };
    if file_ids.len() != files.len() {
        return None;
    }
    file_ids.reverse();

    let mut ids = Vec::with_capacity(paths.len());
    for kind in kinds {
        ids.push(match kind {
            Kind::None => None,
            Kind::File => file_ids.pop(),
            // A link's blob is its target, as git stores it.
            Kind::Link(target) => {
                let out = git_with_input(top, &["hash-object", "--stdin"], &target)?;
                Some(String::from_utf8(out).ok()?.trim().to_string())
            }
        });
    }
    Some(ids)
}

/// The blob id of each of `paths` in `rev`, for those that are files there.
fn blob_ids(top: &Path, rev: &str, paths: &[String]) -> Option<HashMap<String, String>> {
    let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", rev];
    if paths.len() <= MAX_PATHSPECS {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    let out = git(top, &args)?;
    let wanted: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    Some(
        nul_fields(&out)
            .filter_map(|entry| {
                // "<mode> <type> <id>\t<path>"
                let (meta, path) = entry.split_once('\t')?;
                let mut meta = meta.split(' ');
                let (_mode, kind, id) = (meta.next()?, meta.next()?, meta.next()?);
                (kind == "blob" && wanted.contains(path)).then(|| (path.to_string(), id.into()))
            })
            .collect(),
    )
}

/// A blob's content, unless it is too large to keep.
fn blob_content(top: &Path, id: &str) -> Content {
    let size = git(top, &["cat-file", "-s", id])
        .and_then(|o| String::from_utf8(o).ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    match size {
        Some(size) if size <= KEEP_BYTES => git(top, &["cat-file", "blob", id])
            .map(Content::Bytes)
            .unwrap_or(Content::NotKept),
        _ => Content::NotKept,
    }
}

/// A work-tree file's content, unless it is too large to keep.
fn read(path: &Path) -> Content {
    match std::fs::metadata(path) {
        Err(_) => Content::Absent,
        Ok(m) if m.len() > KEEP_BYTES => Content::NotKept,
        Ok(_) => std::fs::read(path)
            .map(Content::Bytes)
            .unwrap_or(Content::NotKept),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        run(&root, &["init", "-q"]);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "a\n").unwrap();
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        run(&root, &["add", "-A"]);
        run(&root, &["commit", "-q", "-m", "init"]);
        (dir, root)
    }

    fn rel(changes: &[TreeChange], root: &Path) -> Vec<String> {
        changes
            .iter()
            .map(|c| c.path.strip_prefix(root).unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn only_what_changed_since_the_snapshot_is_reported() {
        let (_dir, root) = repo();
        // Already changed before the run, and left alone by it.
        std::fs::write(root.join("b.txt"), "b, edited earlier\n").unwrap();
        // Taken from a subfolder: the whole work tree is still watched.
        let snap = Snapshot::take(&root.join("src")).unwrap();
        assert_eq!(snap.top(), root);
        assert!(snap.changes().is_empty());

        std::fs::write(root.join("src/a.rs"), "a2\n").unwrap();
        std::fs::write(root.join("new.txt"), "n\n").unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/out.o"), "ignored").unwrap();
        let changes = snap.changes();
        assert_eq!(rel(&changes, &root), ["new.txt", "src/a.rs"]);
        assert_eq!(changes[0].before, Content::Absent);
        assert_eq!(changes[0].after, Content::Bytes(b"n\n".to_vec()));
        assert_eq!(changes[1].before, Content::Bytes(b"a\n".to_vec()));
        assert_eq!(changes[1].after, Content::Bytes(b"a2\n".to_vec()));

        // A file changed before the run and then again during it shows the
        // run's part only; one deleted shows as gone.
        let snap = Snapshot::take(&root).unwrap();
        std::fs::write(root.join("b.txt"), "b, edited by the run\n").unwrap();
        std::fs::remove_file(root.join("new.txt")).unwrap();
        let changes = snap.changes();
        let by_path: HashMap<String, &TreeChange> =
            rel(&changes, &root).into_iter().zip(&changes).collect();
        assert_eq!(by_path.len(), 2, "{changes:?}");
        assert_eq!(
            by_path["b.txt"].before,
            Content::Bytes(b"b, edited earlier\n".to_vec())
        );
        assert_eq!(by_path["new.txt"].after, Content::Absent);
    }

    #[test]
    fn a_commit_alone_is_no_change_but_what_it_carried_in_is() {
        let (_dir, root) = repo();
        std::fs::write(root.join("b.txt"), "b2\n").unwrap();
        let snap = Snapshot::take(&root).unwrap();
        // The run commits b.txt as it was, then edits and commits a.rs.
        run(&root, &["commit", "-q", "-am", "save"]);
        std::fs::write(root.join("src/a.rs"), "a3\n").unwrap();
        run(&root, &["commit", "-q", "-am", "edit"]);
        let changes = snap.changes();
        assert_eq!(rel(&changes, &root), ["src/a.rs"]);
        assert_eq!(changes[0].before, Content::Bytes(b"a\n".to_vec()));
        assert_eq!(changes[0].after, Content::Bytes(b"a3\n".to_vec()));
    }
}
