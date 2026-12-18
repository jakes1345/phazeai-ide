//! A fence around the shell commands the agent runs: they may read and run
//! anything, but write only inside the project, the temp folder and the
//! build caches. Optionally they get no TCP network either.
//!
//! The approval gate decides *whether* a command runs; this decides what a
//! command that runs can touch. A `cargo test` the user allowed can still be
//! a build script that writes to `~/.ssh`, and a model can hide a write in an
//! innocent-looking pipeline. With the fence, that write fails with
//! "Permission denied" instead of happening.
//!
//! - **Linux:** [Landlock](https://docs.kernel.org/userspace-api/landlock.html),
//!   the kernel's unprivileged sandbox (5.13+), called directly: no helper
//!   program, no root, no new crates. The ruleset is built in this process;
//!   the child applies it to itself between `fork` and `exec`, so the shell
//!   and everything it starts inherit it and can never drop it. Kernels from
//!   6.7 also fence TCP (`network = false`), and from 6.12 the command can't
//!   signal processes outside the fence. On an older kernel `network = false`
//!   keeps the write fence and says the network is not blocked
//!   ([`describe`]); `mode = "on"` refuses instead.
//! - **macOS:** `sandbox-exec` with a generated profile (`deny file-write*`
//!   except the same folders), the mechanism Apple's own tools use.
//! - **Elsewhere** (Windows, very old kernels): no fence. `mode = "auto"`
//!   runs commands as before and says so once; `mode = "on"` refuses them.
//!
//! Configured by `[sandbox]` in `config.toml` ([`SandboxSettings`]) and set
//! once per process with [`configure`].

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

/// Whether commands are fenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Fence commands where this system can; elsewhere run them as before.
    #[default]
    Auto,
    /// Fence every command, and refuse to run commands where that isn't
    /// possible.
    On,
    /// No fence.
    Off,
}

/// The `[sandbox]` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxSettings {
    pub mode: SandboxMode,
    /// More folders commands may write in, besides the project, the temp
    /// folder and the build caches ([`DEFAULT_CACHES`]). `~/` means the home
    /// folder; relative paths are taken from the project.
    pub allow_write: Vec<String>,
    /// Whether commands may open TCP connections (downloads, `git push`,
    /// package installs). Off is enforced on Linux 6.7+ (TCP only; DNS and
    /// other UDP still work) and on macOS.
    pub network: bool,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            mode: SandboxMode::Auto,
            allow_write: Vec::new(),
            network: true,
        }
    }
}

impl SandboxSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Folders under the home folder that build tools write to while building,
/// so a build works inside the fence. Missing ones are skipped.
pub const DEFAULT_CACHES: &[&str] = &[
    ".cache",
    ".cargo/registry",
    ".cargo/git",
    ".npm",
    ".gradle",
    ".m2",
    "go/pkg",
];

static SETTINGS: RwLock<Option<SandboxSettings>> = RwLock::new(None);

/// Set how commands are fenced for the rest of this process (the IDE and CLI
/// call it after loading `config.toml`). Before it is called, the defaults
/// apply.
pub fn configure(settings: SandboxSettings) {
    *SETTINGS.write().unwrap_or_else(|e| e.into_inner()) = Some(settings);
}

pub fn settings() -> SandboxSettings {
    SETTINGS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// What fences commands on this system, or `None`.
pub fn mechanism() -> Option<&'static str> {
    imp::mechanism()
}

/// Whether this system can also take the network away from commands
/// (`network = false`): Linux 6.7+ (Landlock 4) or macOS.
pub fn can_fence_network() -> bool {
    imp::can_fence_network()
}

/// One line for a banner or a status screen.
pub fn describe(settings: &SandboxSettings) -> String {
    describe_for(settings, mechanism(), can_fence_network())
}

/// [`describe`] for a system with fence `mechanism` that can (or can't)
/// also block the network.
fn describe_for(
    settings: &SandboxSettings,
    mechanism: Option<&str>,
    can_fence_network: bool,
) -> String {
    match (settings.mode, mechanism) {
        (SandboxMode::Off, _) => "Commands are not fenced ([sandbox] mode = \"off\").".into(),
        (SandboxMode::On, Some(_)) if !settings.network && !can_fence_network => {
            "Commands are refused: [sandbox] network = false and mode = \"on\", but this \
             system can't block the network (it needs Linux 6.7 or newer)."
                .into()
        }
        (_, Some(how)) => format!(
            "Commands can write only in the project, temp and build caches ({how}){}.",
            match (settings.network, can_fence_network) {
                (true, _) => "",
                (false, true) => ", with no network",
                (false, false) => {
                    "; the network is NOT blocked: this system can't (it needs Linux 6.7 or newer)"
                }
            }
        ),
        (SandboxMode::On, None) => {
            "Commands are refused: [sandbox] mode = \"on\" but this system can't fence them.".into()
        }
        (SandboxMode::Auto, None) => "Commands are not fenced: this system can't.".into(),
    }
}

/// The folders a command may write in: the project, the temp folders, the
/// build caches and `[sandbox] allow_write`, resolved and deduplicated.
/// Folders that don't exist are left out (a rule needs an open folder).
pub fn writable_paths(
    root: &Path,
    settings: &SandboxSettings,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = vec![
        root.to_path_buf(),
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
    ];
    if cfg!(target_os = "linux") {
        paths.push(PathBuf::from("/dev/shm"));
    }
    if cfg!(target_os = "macos") {
        // Per-user temp and cache folders (what $TMPDIR points into).
        paths.push(PathBuf::from("/private/var/folders"));
    }
    if let Some(home) = home {
        paths.extend(DEFAULT_CACHES.iter().map(|c| home.join(c)));
    }
    for extra in &settings.allow_write {
        let extra = extra.trim();
        if extra.is_empty() {
            continue;
        }
        let path = match (extra.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            (Some(_), None) => continue,
            _ if extra == "~" => match home {
                Some(home) => home.to_path_buf(),
                None => continue,
            },
            _ => root.join(extra),
        };
        paths.push(path);
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths {
        let Ok(real) = path.canonicalize() else {
            continue;
        };
        if real.is_dir() && !out.contains(&real) {
            out.push(real);
        }
    }
    out
}

/// Device files every shell writes to (`> /dev/null`).
pub const WRITABLE_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/tty",
    "/dev/random",
    "/dev/urandom",
];

/// A command line made ready to run inside the fence.
pub struct Prepared {
    /// The program to start (the shell, or `sandbox-exec` on macOS).
    pub program: String,
    pub args: Vec<String>,
    /// What fences it, or `None` when it runs unfenced.
    pub fenced_by: Option<&'static str>,
    #[cfg(target_os = "linux")]
    ruleset: Option<imp::Ruleset>,
}

impl Prepared {
    /// A `tokio` command for this, with the fence applied to the child.
    pub fn command(self) -> tokio::process::Command {
        let mut cmd = crate::process::tokio_command(&self.program);
        cmd.args(&self.args);
        #[cfg(target_os = "linux")]
        if let Some(ruleset) = self.ruleset {
            ruleset.apply_in_child(&mut cmd);
        }
        cmd
    }
}

/// Why a command can't run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

/// Make `bash -c script` ready to run with `root` as the project.
pub fn prepare_shell(
    script: &str,
    root: &Path,
    settings: &SandboxSettings,
) -> Result<Prepared, Refused> {
    let plain = || Prepared {
        program: "bash".into(),
        args: vec!["-c".into(), script.into()],
        fenced_by: None,
        #[cfg(target_os = "linux")]
        ruleset: None,
    };
    if settings.mode == SandboxMode::Off {
        return Ok(plain());
    }
    let home = dirs::home_dir();
    let writable = writable_paths(root, settings, home.as_deref());
    match imp::prepare(script, &writable, settings) {
        Ok(Some(prepared)) => Ok(prepared),
        Ok(None) if settings.mode == SandboxMode::Auto => Ok(plain()),
        Ok(None) => Err(Refused(
            "[sandbox] mode is \"on\", but this system can't fence commands (it needs Linux 5.13+ with Landlock, or macOS). Set mode = \"auto\" or \"off\" in config.toml to run commands without the fence.".into(),
        )),
        Err(e) if settings.mode == SandboxMode::Auto => {
            tracing::warn!("command sandbox unavailable, running unfenced: {e}");
            Ok(plain())
        }
        Err(e) => Err(Refused(format!("couldn't set up the command sandbox: {e}"))),
    }
}

/// A line to add to a failed command's output when the fence probably
/// caused the failure, so the model (and the user) know why.
pub fn denial_hint(stderr: &str, fenced: bool) -> Option<&'static str> {
    let denied = stderr.contains("Permission denied")
        || stderr.contains("Operation not permitted")
        || stderr.contains("Read-only file system");
    (fenced && denied).then_some(
        "Note: commands run in a sandbox that lets them write only inside the project, the temp folder and build caches. A write elsewhere is refused; the user can allow a folder with [sandbox] allow_write in config.toml.",
    )
}

#[cfg(target_os = "linux")]
mod imp {
    //! Landlock, through the kernel's system calls directly.

    use super::{Prepared, SandboxSettings, WRITABLE_DEVICES};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::raw::{c_int, c_long, c_ulong};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;

    extern "C" {
        // From the C library std already links (glibc and musl both).
        fn syscall(number: c_long, ...) -> c_long;
        fn prctl(option: c_int, ...) -> c_int;
    }

    // Landlock's system calls have the same numbers on every architecture.
    const SYS_CREATE_RULESET: c_long = 444;
    const SYS_ADD_RULE: c_long = 445;
    const SYS_RESTRICT_SELF: c_long = 446;
    const CREATE_RULESET_VERSION: u32 = 1;
    const RULE_PATH_BENEATH: c_int = 1;
    const PR_SET_NO_NEW_PRIVS: c_int = 38;
    const O_PATH: c_int = 0o10_000_000;

    // Filesystem rights (`LANDLOCK_ACCESS_FS_*`).
    const WRITE_FILE: u64 = 1 << 1;
    const REMOVE_DIR: u64 = 1 << 4;
    const REMOVE_FILE: u64 = 1 << 5;
    const MAKE_CHAR: u64 = 1 << 6;
    const MAKE_DIR: u64 = 1 << 7;
    const MAKE_REG: u64 = 1 << 8;
    const MAKE_SOCK: u64 = 1 << 9;
    const MAKE_FIFO: u64 = 1 << 10;
    const MAKE_BLOCK: u64 = 1 << 11;
    const MAKE_SYM: u64 = 1 << 12;
    const REFER: u64 = 1 << 13; // ABI 2
    const TRUNCATE: u64 = 1 << 14; // ABI 3
                                   // Network rights (`LANDLOCK_ACCESS_NET_*`, ABI 4).
    const BIND_TCP: u64 = 1 << 0;
    const CONNECT_TCP: u64 = 1 << 1;
    // `LANDLOCK_SCOPE_SIGNAL` (ABI 6): no signals to processes outside.
    const SCOPE_SIGNAL: u64 = 1 << 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The Landlock version this kernel speaks, 0 when it has none (too old,
    /// or turned off at boot).
    pub fn abi_version() -> i64 {
        // SAFETY: with a null attribute, size 0 and the VERSION flag the call
        // only returns a number.
        let v = unsafe {
            syscall(
                SYS_CREATE_RULESET,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
        };
        if v < 0 {
            0
        } else {
            v as i64
        }
    }

    pub fn mechanism() -> Option<&'static str> {
        (abi_version() >= 1).then_some("Landlock")
    }

    pub fn can_fence_network() -> bool {
        abi_version() >= 4
    }

    /// Write rights this ABI knows. Rights a kernel doesn't know can't be
    /// named, or the ruleset is refused.
    fn write_rights(abi: i64) -> u64 {
        let mut rights = WRITE_FILE
            | REMOVE_DIR
            | REMOVE_FILE
            | MAKE_CHAR
            | MAKE_DIR
            | MAKE_REG
            | MAKE_SOCK
            | MAKE_FIFO
            | MAKE_BLOCK
            | MAKE_SYM;
        if abi >= 2 {
            rights |= REFER;
        }
        if abi >= 3 {
            rights |= TRUNCATE;
        }
        rights
    }

    /// The rights that apply to a file (not a folder) among `rights`.
    fn file_rights(rights: u64) -> u64 {
        rights & (WRITE_FILE | TRUNCATE)
    }

    /// A built ruleset, applied by each child to itself.
    #[derive(Clone)]
    pub struct Ruleset(Arc<OwnedFd>);

    impl Ruleset {
        pub fn apply_in_child(self, cmd: &mut tokio::process::Command) {
            let fd = self.0.as_raw_fd();
            let keep = self.0;
            // SAFETY: the closure runs in the child between fork and exec, and
            // makes only two system calls (async-signal-safe), allocating
            // nothing. `keep` holds the descriptor open in this process until
            // the command (and the closure) is dropped.
            unsafe {
                cmd.pre_exec(move || {
                    let _ = &keep;
                    if prctl(
                        PR_SET_NO_NEW_PRIVS,
                        1 as c_ulong,
                        0 as c_ulong,
                        0 as c_ulong,
                        0 as c_ulong,
                    ) != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if syscall(SYS_RESTRICT_SELF, fd, 0u32) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }

    /// Build the ruleset: write rights handled (so denied) everywhere except
    /// beneath `writable` and on the shell's device files; TCP denied when
    /// `network` is off and the kernel can fence it; signals scoped when the
    /// kernel can.
    pub fn build(writable: &[PathBuf], settings: &SandboxSettings) -> io::Result<Option<Ruleset>> {
        let abi = abi_version();
        if abi < 1 {
            return Ok(None);
        }
        let rights = write_rights(abi);
        check_network(abi, settings)?;
        let attr = RulesetAttr {
            handled_access_fs: rights,
            handled_access_net: if !settings.network && abi >= 4 {
                BIND_TCP | CONNECT_TCP
            } else {
                0
            },
            scoped: if abi >= 6 { SCOPE_SIGNAL } else { 0 },
        };
        // Older kernels take a shorter attribute and refuse unknown fields.
        let size = match abi {
            1..=3 => 8usize,
            4 | 5 => 16,
            _ => std::mem::size_of::<RulesetAttr>(),
        };
        // SAFETY: `attr` is a valid, live RulesetAttr of at least `size` bytes.
        let fd = unsafe { syscall(SYS_CREATE_RULESET, &attr as *const RulesetAttr, size, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel just returned this descriptor, owned by no one else.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as c_int) };
        for dir in writable {
            add_rule(&ruleset, dir, rights)?;
        }
        for device in WRITABLE_DEVICES {
            let path = std::path::Path::new(device);
            if path.exists() {
                add_rule(&ruleset, path, file_rights(rights))?;
            }
        }
        Ok(Some(Ruleset(Arc::new(ruleset))))
    }

    /// A kernel that can't fence TCP (Landlock < 4) still fences writes:
    /// losing the network fence must not cost the write fence too. Only mode
    /// "on" insists on both, and is refused.
    pub(super) fn check_network(abi: i64, settings: &SandboxSettings) -> io::Result<()> {
        if settings.network || abi >= 4 {
            return Ok(());
        }
        if settings.mode == super::SandboxMode::On {
            return Err(io::Error::other(
                "network = false needs Linux 6.7 or newer (Landlock 4)",
            ));
        }
        tracing::warn!(
            "[sandbox] network = false: this kernel can't block the network \
             (needs Linux 6.7+); commands are fenced for writes only"
        );
        Ok(())
    }

    fn add_rule(ruleset: &OwnedFd, path: &std::path::Path, rights: u64) -> io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH)
            .open(path)?;
        let attr = PathBeneathAttr {
            allowed_access: rights,
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: both descriptors are open; `attr` is valid for the call.
        let r = unsafe {
            syscall(
                SYS_ADD_RULE,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &attr as *const PathBeneathAttr,
                0u32,
            )
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
        }
        Ok(())
    }

    pub fn prepare(
        script: &str,
        writable: &[PathBuf],
        settings: &SandboxSettings,
    ) -> io::Result<Option<Prepared>> {
        Ok(build(writable, settings)?.map(|ruleset| Prepared {
            program: "bash".into(),
            args: vec!["-c".into(), script.into()],
            fenced_by: Some("Landlock"),
            ruleset: Some(ruleset),
        }))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    //! `sandbox-exec` with a generated profile.

    use super::{Prepared, SandboxSettings, WRITABLE_DEVICES};
    use std::io;
    use std::path::PathBuf;

    const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

    pub fn mechanism() -> Option<&'static str> {
        std::path::Path::new(SANDBOX_EXEC)
            .exists()
            .then_some("sandbox-exec")
    }

    pub fn can_fence_network() -> bool {
        mechanism().is_some()
    }

    pub fn prepare(
        script: &str,
        writable: &[PathBuf],
        settings: &SandboxSettings,
    ) -> io::Result<Option<Prepared>> {
        if mechanism().is_none() {
            return Ok(None);
        }
        Ok(Some(Prepared {
            program: SANDBOX_EXEC.into(),
            args: vec![
                "-p".into(),
                super::macos_profile(writable, WRITABLE_DEVICES, settings.network),
                "bash".into(),
                "-c".into(),
                script.into(),
            ],
            fenced_by: Some("sandbox-exec"),
        }))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{Prepared, SandboxSettings};
    use std::path::PathBuf;

    pub fn mechanism() -> Option<&'static str> {
        None
    }

    pub fn can_fence_network() -> bool {
        false
    }

    pub fn prepare(
        _: &str,
        _: &[PathBuf],
        _: &SandboxSettings,
    ) -> std::io::Result<Option<Prepared>> {
        Ok(None)
    }
}

/// The macOS sandbox profile: everything allowed except writing outside
/// `writable` and `devices`, and (with `network` off) IP traffic. Built on
/// every system so it can be tested anywhere.
pub fn macos_profile(writable: &[PathBuf], devices: &[&str], network: bool) -> String {
    fn quote(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
    let mut p =
        String::from("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n");
    for dir in writable {
        p.push_str(&format!("  (subpath {})\n", quote(&dir.to_string_lossy())));
    }
    for dev in devices {
        p.push_str(&format!("  (literal {})\n", quote(dev)));
    }
    p.push_str("  (regex #\"^/dev/ttys[0-9]+$\"))\n");
    if !network {
        p.push_str("(deny network-outbound (remote ip))\n(deny network-inbound (local ip))\n");
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_paths_are_resolved_deduplicated_and_existing_only() {
        let root = tempfile_dir("root");
        let home = tempfile_dir("home");
        std::fs::create_dir_all(home.join(".cargo/registry")).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        let settings = SandboxSettings {
            allow_write: vec!["~/extra".into(), "out".into(), "missing".into(), " ".into()],
            ..Default::default()
        };
        std::fs::create_dir_all(home.join("extra")).unwrap();
        let paths = writable_paths(&root, &settings, Some(&home));
        let root = root.canonicalize().unwrap();
        let home = home.canonicalize().unwrap();
        assert_eq!(paths[0], root);
        assert!(paths.contains(&home.join(".cargo/registry")));
        assert!(paths.contains(&home.join("extra")));
        assert!(paths.contains(&root.join("out")));
        assert!(!paths.iter().any(|p| p.ends_with("missing")));
        assert!(
            !paths.contains(&home.join(".npm")),
            "missing caches are skipped"
        );
        let mut sorted = paths.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), paths.len());
    }

    #[test]
    fn off_runs_plain_bash() {
        let settings = SandboxSettings {
            mode: SandboxMode::Off,
            ..Default::default()
        };
        let p = prepare_shell("echo hi", Path::new("/"), &settings).unwrap();
        assert_eq!(p.program, "bash");
        assert_eq!(p.args, ["-c", "echo hi"]);
        assert!(p.fenced_by.is_none());
    }

    #[test]
    fn the_macos_profile_denies_writes_outside_and_escapes_paths() {
        let profile = macos_profile(
            &[PathBuf::from("/Users/me/my \"proj\"\\x")],
            &["/dev/null"],
            false,
        );
        assert!(profile.starts_with("(version 1)\n(allow default)\n(deny file-write*)\n"));
        assert!(profile.contains("(subpath \"/Users/me/my \\\"proj\\\"\\\\x\")"));
        assert!(profile.contains("(literal \"/dev/null\")"));
        assert!(profile.contains("(deny network-outbound (remote ip))"));
        assert!(!macos_profile(&[], &[], true).contains("network"));
    }

    #[test]
    fn the_hint_shows_only_for_fenced_permission_errors() {
        assert!(denial_hint("touch: /etc/x: Permission denied", true).is_some());
        assert!(denial_hint("touch: /etc/x: Permission denied", false).is_none());
        assert!(denial_hint("error: no such file", true).is_none());
    }

    #[test]
    fn describe_says_what_is_really_enforced() {
        let off = SandboxSettings {
            network: false,
            ..Default::default()
        };
        let on = SandboxSettings {
            mode: SandboxMode::On,
            ..off.clone()
        };
        let net = SandboxSettings::default();
        assert!(describe_for(&net, Some("Landlock"), false).ends_with("(Landlock)."));
        assert!(describe_for(&off, Some("Landlock"), true).contains("with no network"));
        let text = describe_for(&off, Some("Landlock"), false);
        assert!(
            text.contains("write only") && text.contains("NOT blocked"),
            "{text}"
        );
        assert!(!text.contains("with no network"), "{text}");
        assert!(describe_for(&on, Some("Landlock"), false).starts_with("Commands are refused"));
        assert!(describe_for(&on, Some("Landlock"), true).contains("with no network"));
        assert!(describe_for(&off, None, false).contains("not fenced"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_old_kernel_keeps_the_write_fence_when_the_network_cant_be_fenced() {
        use super::imp::check_network;
        let off = SandboxSettings {
            network: false,
            ..Default::default()
        };
        let on = SandboxSettings {
            mode: SandboxMode::On,
            ..off.clone()
        };
        for abi in 1..=3 {
            assert!(
                check_network(abi, &off).is_ok(),
                "auto still builds the fence"
            );
            assert!(check_network(abi, &on).is_err(), "on refuses");
            assert!(check_network(abi, &SandboxSettings::default()).is_ok());
        }
        assert!(check_network(4, &on).is_ok());
    }

    #[test]
    fn config_table_reads_and_defaults() {
        let s: SandboxSettings = toml::from_str("mode = \"on\"\nnetwork = false").unwrap();
        assert_eq!(s.mode, SandboxMode::On);
        assert!(!s.network);
        assert!(s.allow_write.is_empty());
        assert!(SandboxSettings::default().is_default());
        assert!(toml::from_str::<SandboxSettings>("mode = \"maybe\"").is_err());
    }

    fn tempfile_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phaze-sandbox-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The fence for real: a child shell under it. These run on every Linux
    /// CI machine: where the kernel has Landlock they check that it fences,
    /// and where it hasn't they check that "on" refuses and "auto" runs.
    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;

        async fn run(
            script: &str,
            root: &Path,
            settings: &SandboxSettings,
        ) -> Result<(i32, String, Option<&'static str>), Refused> {
            let prepared = prepare_shell(script, root, settings)?;
            let fenced = prepared.fenced_by;
            let mut cmd = prepared.command();
            cmd.current_dir(root);
            let out = cmd.output().await.unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            Ok((out.status.code().unwrap_or(-1), text, fenced))
        }

        #[tokio::test]
        async fn writes_outside_the_project_are_refused_and_inside_work() {
            let root = tempfile_dir("proj");
            // Outside the project and outside /tmp: a folder in the home
            // folder that no default allows.
            let home = dirs::home_dir().unwrap();
            let outside = home.join(format!(
                "phaze-sandbox-outside-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&outside).unwrap();
            let settings = SandboxSettings::default();
            let script = format!(
                "echo in > inside.txt && mkdir sub && echo ok > sub/f && cat /etc/hostname >/dev/null; \
                 echo out > '{}/x.txt'; echo exit=$?",
                outside.display()
            );
            let (_, text, fenced) = run(&script, &root, &settings).await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("inside.txt")).unwrap(),
                "in\n"
            );
            assert_eq!(std::fs::read_to_string(root.join("sub/f")).unwrap(), "ok\n");
            if super::super::imp::abi_version() >= 1 {
                assert_eq!(fenced, Some("Landlock"));
                assert!(text.contains("Permission denied"), "{text}");
                assert!(text.contains("exit=1"), "{text}");
                assert!(
                    !outside.join("x.txt").exists(),
                    "the write outside was blocked"
                );
                // Deleting and renaming out of the fence are blocked too.
                std::fs::write(outside.join("keep.txt"), "keep").unwrap();
                let (_, text, _) = run(
                    &format!(
                        "rm -f '{0}/keep.txt'; mv '{0}/keep.txt' moved.txt; echo done",
                        outside.display()
                    ),
                    &root,
                    &settings,
                )
                .await
                .unwrap();
                assert!(outside.join("keep.txt").exists(), "{text}");
                // /dev/null and the temp folder still work.
                let (code, text, _) = run(
                    "echo x > /dev/null && t=$(mktemp) && echo y > $t && rm $t",
                    &root,
                    &settings,
                )
                .await
                .unwrap();
                assert_eq!(code, 0, "{text}");
            } else {
                assert_eq!(fenced, None);
                assert!(
                    outside.join("x.txt").exists(),
                    "auto runs unfenced without Landlock"
                );
                let on = SandboxSettings {
                    mode: SandboxMode::On,
                    ..Default::default()
                };
                assert!(prepare_shell("true", &root, &on).is_err());
            }
            let _ = std::fs::remove_dir_all(&outside);
            let _ = std::fs::remove_dir_all(&root);
        }

        #[tokio::test]
        async fn a_command_cannot_escape_the_fence_it_was_started_in() {
            if super::super::imp::abi_version() < 1 {
                return assert!(mechanism().is_none());
            }
            let root = tempfile_dir("proj2");
            let home = dirs::home_dir().unwrap();
            let outside = home.join(format!(
                "phaze-sandbox-esc-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&outside).unwrap();
            // A child of a child (nohup, a script, a new bash) is still fenced,
            // and setuid programs can't lift it (no_new_privs).
            let script = format!(
                "bash -c \"sh -c 'echo x > {0}/a'\"; python3 -c \"open('{0}/b','w')\" 2>&1; echo done",
                outside.display()
            );
            let (_, text, _) = run(&script, &root, &SandboxSettings::default())
                .await
                .unwrap();
            assert!(text.contains("done"), "{text}");
            assert!(!outside.join("a").exists(), "{text}");
            assert!(!outside.join("b").exists(), "{text}");
            let _ = std::fs::remove_dir_all(&outside);
            let _ = std::fs::remove_dir_all(&root);
        }

        #[tokio::test]
        async fn network_off_blocks_tcp_where_the_kernel_can() {
            let root = tempfile_dir("proj4");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected");
            let (code, text, _) = run(&script, &root, &SandboxSettings::default())
                .await
                .unwrap();
            assert_eq!(code, 0, "network on by default: {text}");
            let off = SandboxSettings {
                network: false,
                ..Default::default()
            };
            if super::super::imp::abi_version() >= 4 {
                let (code, text, _) = run(&script, &root, &off).await.unwrap();
                assert_ne!(code, 0, "{text}");
                assert!(!text.contains("connected"), "{text}");
            } else {
                // A kernel that can't fence TCP says so instead of pretending,
                // and in mode "auto" still fences writes.
                let on = SandboxSettings {
                    mode: SandboxMode::On,
                    ..off.clone()
                };
                assert!(prepare_shell("true", &root, &on).is_err());
                assert!(describe(&off).contains("NOT blocked"), "{}", describe(&off));
                if super::super::imp::abi_version() >= 1 {
                    let prepared = prepare_shell("true", &root, &off).unwrap();
                    assert_eq!(prepared.fenced_by, Some("Landlock"));
                }
            }
            drop(listener);
            let _ = std::fs::remove_dir_all(&root);
        }

        #[tokio::test]
        async fn allow_write_opens_a_folder() {
            if super::super::imp::abi_version() < 1 {
                return assert!(mechanism().is_none());
            }
            let root = tempfile_dir("proj3");
            let home = dirs::home_dir().unwrap();
            let name = format!("phaze-sandbox-allowed-{}", uuid::Uuid::new_v4().simple());
            let allowed = home.join(&name);
            std::fs::create_dir_all(&allowed).unwrap();
            let settings = SandboxSettings {
                allow_write: vec![format!("~/{name}")],
                ..Default::default()
            };
            let (code, text, _) = run(
                &format!("echo y > '{}/ok'", allowed.display()),
                &root,
                &settings,
            )
            .await
            .unwrap();
            assert_eq!(code, 0, "{text}");
            assert!(allowed.join("ok").exists());
            let _ = std::fs::remove_dir_all(&allowed);
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
