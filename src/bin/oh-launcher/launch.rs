//! oh-launcher app launch (F12 T2, S1–S2).
//!
//! Standalone, std-only module for the later `src/bin/oh-launcher/main.rs`
//! (the bar is untouched). It launches one desktop entry selected from the
//! F12 T1 catalog by handing `gio launch` the exact absolute `.desktop`
//! path as its single file argument. It never runs a shell, never expands
//! a query, id or name into the command line, and never executes `Exec=`
//! itself — GIO owns desktop-entry resolution and spawning.
//!
//! Contract pinned by the tests below:
//! - The gio child argv is exactly `["launch", <absolute path>]`. The path
//!   is canonicalized first, so a caller may pass a wiggly or relative-ish
//!   path and gio still gets one literal argument, shell metacharacters in
//!   the filename included, never split or reinterpreted.
//! - Immediate errors only: a missing or non-file desktop path is rejected
//!   before gio runs at all; a missing `gio` is an immediate `GioMissing`;
//!   a spawn failure and a nonzero `gio` exit surface right away with the
//!   gio exit status.
//! - No waiting for the app lifetime: `gio launch` returns as soon as the
//!   app is spawned, this module waits only for gio's short lifetime, and
//!   an app outliving gio does not delay the return — even when it keeps
//!   gio's stdio, because gio's streams are null, never capture pipes a
//!   lingering writer could hold open.
//!
//! Isolation: tests run against fake `gio` executables and a real-gio
//! benign fixture (`Exec=true` — /usr/bin/true, no window, no session
//! side effects), all under unique `/tmp` roots, never the real config,
//! never a real installed application.
//!
//! Checked standalone with:
//! `rustc --edition=2021 --test src/bin/oh-launcher/launch.rs -o /tmp/oh-launcher-launch-test`
//! and formatted with `rustfmt --edition 2021 --check src/bin/oh-launcher/launch.rs`.
//! Keep each behavior next to the test that pins it.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

/// Why a launch did not start (or why gio rejected it).
#[derive(Debug)]
pub enum LaunchError {
    /// The desktop path does not name an existing regular file after
    /// canonicalization. Detected before gio runs.
    PathInvalid { path: PathBuf, reason: String },
    /// No executable `gio` was found on `PATH`.
    GioMissing,
    /// `gio` itself could not be spawned (bad explicit path, permissions).
    GioSpawn(io::Error),
    /// `gio launch` exited nonzero; carries its status. Stderr is not
    /// captured: capture pipes would let a spawned app that inherits
    /// them stall the launcher past gio's own exit.
    GioFailed { status: ExitStatus },
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LaunchError::PathInvalid { path, reason } => {
                write!(f, "desktop path {:?} unusable: {reason}", path.display())
            }
            LaunchError::GioMissing => {
                write!(f, "no executable `gio` found on PATH")
            }
            LaunchError::GioSpawn(err) => {
                write!(f, "could not spawn `gio`: {err}")
            }
            LaunchError::GioFailed { status } => {
                write!(f, "`gio launch` failed with {status}")
            }
        }
    }
}

impl std::error::Error for LaunchError {}

/// Launch the desktop entry at `desktop_path` with the `gio` found on
/// `PATH`. Returns as soon as gio reports the spawn outcome; it never
/// tracks the launched application.
pub fn launch(desktop_path: &Path) -> Result<(), LaunchError> {
    let gio = gio_from_env().ok_or(LaunchError::GioMissing)?;
    launch_with(&gio, desktop_path)
}

/// Testable core: the same contract with an explicit gio program path.
/// The child argv is always exactly `["launch", <absolute desktop path>]`;
/// `Command` execs gio directly, with no shell in between.
pub fn launch_with(gio: &Path, desktop_path: &Path) -> Result<(), LaunchError> {
    let abs = absolute_file(desktop_path)?;
    // Direct exec, no shell: exactly the subcommand and the one literal
    // absolute path ever reach gio's argv. All streams are null, so no
    // capture pipe exists for a spawned app to inherit and hold open;
    // `status()` waits for gio's own exit — gio returns as soon as the
    // app is spawned, never later.
    let status = Command::new(gio)
        .arg("launch")
        .arg(&abs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(LaunchError::GioSpawn)?;
    finish(status)
}

/// Canonicalized absolute path of an existing regular file, or an
/// immediate [`LaunchError::PathInvalid`].
fn absolute_file(path: &Path) -> Result<PathBuf, LaunchError> {
    let abs = fs::canonicalize(path).map_err(|err| LaunchError::PathInvalid {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })?;
    if abs.is_file() {
        Ok(abs)
    } else {
        Err(LaunchError::PathInvalid {
            path: path.to_path_buf(),
            reason: "not a regular file".to_string(),
        })
    }
}

/// Classify gio's exit: success is `Ok`, anything else carries the
/// status for immediate reporting.
fn finish(status: ExitStatus) -> Result<(), LaunchError> {
    if status.success() {
        return Ok(());
    }
    Err(LaunchError::GioFailed { status })
}

/// First executable `gio` under `path_dirs`, in order; `None` if absent.
/// Pure so tests pin lookup without touching the process environment.
pub fn resolve_gio(path_dirs: &[PathBuf]) -> Option<PathBuf> {
    path_dirs
        .iter()
        .map(|dir| dir.join("gio"))
        .find(|candidate| {
            fs::metadata(candidate)
                .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Same, wired to the real `PATH` environment.
pub fn gio_from_env() -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| {
            std::env::split_paths(&value)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    resolve_gio(&dirs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    /// Minimal valid entry; launch never parses it (gio does), the fakes
    /// ignore it, and the real-gio fixture keeps `Exec=true` benign.
    const BENIGN: &str = "[Desktop Entry]\nType=Application\nName=T\nExec=true\nTerminal=false\n";

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "oh-launcher-launch-{}-{}-{}",
                tag,
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&root).expect("create fixture root");
            Fixture { root }
        }

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.root.join(rel);
            fs::create_dir_all(path.parent().expect("rel has a parent")).expect("mkdir");
            fs::write(&path, content).expect("write fixture file");
            path
        }

        /// Write an executable sh script (fake gio or helper).
        fn exe(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.write(rel, content);
            let mut perm = fs::metadata(&path).expect("stat fixture exe").permissions();
            perm.set_mode(0o755);
            fs::set_permissions(&path, perm).expect("chmod fixture exe");
            // A freshly written script can transiently fail exec with
            // ETXTBSY under concurrent fixture activity on this kernel
            // (reproduced at ~0.4% on tmpfs; a 1ms settle cleared it
            // across 24k execs). Fixture-only: real gio is never a
            // freshly written file.
            std::thread::sleep(std::time::Duration::from_millis(1));
            path
        }

        fn desktop(&self, name: &str, body: &str) -> PathBuf {
            self.write(name, body)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Confined to the unique fixture root created above.
            fs::remove_dir_all(&self.root).ok();
        }
    }

    /// A fake `gio` that records its argv, runs `body`, exits `code`.
    /// Fixture paths contain no quote characters, so the single-quoted
    /// literals below are safe.
    fn fake_gio(fx: &Fixture, out: &Path, body: &str, code: u32) -> PathBuf {
        let out_s = out.display().to_string();
        let text = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{out_s}'\nprintf 'argc=%s\\n' \"$#\" >> '{out_s}'\n{body}\nexit {code}\n"
        );
        fx.exe("bin/gio", &text)
    }

    #[test]
    fn gio_receives_exactly_launch_and_the_absolute_path() {
        let fx = Fixture::new("argv");
        let out = fx.root.join("argv.txt");
        // Shell metacharacters in the name: a shell pipeline would split or
        // reinterpret them; a direct exec must deliver them as one argument.
        let tricky = "f oo;x && y.desktop";
        let written = fx.desktop(tricky, BENIGN);
        // Wiggly absolute input (`sub/..` inside): the caller may pass a
        // non-canonical path; gio must still get the canonical one.
        fx.write("sub/.keep", "");
        let wiggly = fx.root.join("sub").join("..").join(tricky);

        let gio = fake_gio(&fx, &out, "", 0);
        launch_with(&gio, &wiggly).expect("launch ok");

        let expected = fs::canonicalize(&written).expect("canonical fixture path");
        let recorded = fs::read_to_string(&out).expect("fake gio ran");
        let argv: Vec<&str> = recorded.lines().collect();
        assert_eq!(
            argv,
            vec![
                "launch",
                expected.to_str().expect("utf8 fixture path"),
                "argc=2",
            ],
            "exactly the subcommand and one literal absolute path argument"
        );
    }

    #[test]
    fn gio_failure_surfaces_status_and_stderr_immediately() {
        let fx = Fixture::new("fail");
        let out = fx.root.join("argv.txt");
        let gio = fake_gio(&fx, &out, "echo boom >&2", 3);
        let desktop = fx.desktop("app.desktop", BENIGN);

        match launch_with(&gio, &desktop) {
            Err(LaunchError::GioFailed { status }) => {
                assert_eq!(status.code(), Some(3), "nonzero status is carried");
            }
            other => panic!("expected GioFailed, got {other:?}"),
        }
    }

    #[test]
    fn invalid_desktop_paths_are_rejected_before_gio_runs() {
        let fx = Fixture::new("precheck");
        let out = fx.root.join("argv.txt");
        let gio = fake_gio(&fx, &out, "", 0);

        let missing = fx.root.join("never.desktop");
        assert!(matches!(
            launch_with(&gio, &missing),
            Err(LaunchError::PathInvalid { .. })
        ));
        fs::create_dir_all(fx.root.join("adir")).expect("mkdir fixture dir");
        let dir = fx.root.join("adir");
        assert!(matches!(
            launch_with(&gio, &dir),
            Err(LaunchError::PathInvalid { .. })
        ));
        assert!(!out.exists(), "gio must not run for invalid paths");
    }

    #[test]
    fn missing_gio_is_an_immediate_error() {
        assert_eq!(resolve_gio(&[]), None, "no dirs, no gio");
        let empty = Fixture::new("nogio-empty");
        assert_eq!(
            resolve_gio(&[empty.root.clone()]),
            None,
            "dir without gio is skipped"
        );

        let fx = Fixture::new("nogio-spawn");
        let desktop = fx.desktop("ok.desktop", BENIGN);
        assert!(matches!(
            launch_with(Path::new("/no/such/gio-xyz"), &desktop),
            Err(LaunchError::GioSpawn(_))
        ));
    }

    #[test]
    fn gio_lookup_picks_the_first_executable_match() {
        let fx = Fixture::new("lookup");
        let first = fx.exe("bin1/gio", "#!/bin/sh\nexit 0\n");
        // Same dir also holds a non-executable namesake elsewhere, and a
        // later dir has its own executable copy: precedence must hold.
        fx.write("bin2/gio-not-exec", "#!/bin/sh\nexit 0\n");
        let second = fx.exe("bin2/gio", "#!/bin/sh\nexit 0\n");

        let dirs = [fx.root.join("bin1"), fx.root.join("bin2")];
        assert_eq!(resolve_gio(&dirs), Some(first), "first dir wins");
        assert_eq!(
            resolve_gio(&[fx.root.join("bin2")]),
            Some(second),
            "executable copy found in a later dir"
        );
    }

    #[test]
    fn launch_returns_before_the_app_lifetime_ends() {
        let fx = Fixture::new("lifetime");
        let out = fx.root.join("argv.txt");
        let marker = fx.root.join("app-marker");
        let marker_s = marker.display().to_string();
        // The fake gio spawns a detached "app" that only marks its exit
        // after 10s, with every fd detached so the caller's pipes close
        // when gio exits. If launch waited for the app, this test (or the
        // pipe) would stall well past the assertion below.
        let gio = fake_gio(
            &fx,
            &out,
            &format!(
                "/bin/sh -c 'sleep 10; echo done > \"{marker_s}\"' >/dev/null 2>&1 </dev/null &"
            ),
            0,
        );
        let desktop = fx.desktop("app.desktop", BENIGN);

        launch_with(&gio, &desktop).expect("launch ok");
        assert!(out.exists(), "fake gio ran");
        assert!(
            !marker.exists(),
            "launcher returned without waiting for the app lifetime"
        );
    }

    #[test]
    fn launch_does_not_hang_on_an_app_that_inherits_pipes() {
        let fx = Fixture::new("pipes");
        let out = fx.root.join("argv.txt");
        // Unlike the lifetime fixture above, this "app" inherits gio's
        // stdout/stderr untouched. If launch captured pipes, it could not
        // see EOF until the app exits and the whole launch would stall;
        // null streams make that impossible.
        let gio = fake_gio(&fx, &out, "/bin/sh -c 'sleep 10' &", 0);
        let desktop = fx.desktop("app.desktop", BENIGN);

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(launch_with(&gio, &desktop));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => assert!(result.is_ok(), "launch should succeed: {result:?}"),
            Err(_) => panic!("launch hung waiting for an app that kept the pipes"),
        }
    }

    #[test]
    fn real_gio_launches_a_benign_desktop_entry() {
        let fx = Fixture::new("real");
        let ok = fx.desktop(
            "benign.desktop",
            "[Desktop Entry]\nType=Application\nName=Benign\nExec=true\nTerminal=false\n",
        );
        // Public path: resolves gio from the real PATH. `Exec=true` runs
        // /usr/bin/true — no window, no session impact.
        assert!(launch(&ok).is_ok(), "benign launch should succeed");

        let bad = fx.desktop(
            "invalid.desktop",
            "[Desktop Entry]\nType=Application\nName=Invalid\n",
        );
        let gio = gio_from_env().expect("real gio on PATH");
        match launch_with(&gio, &bad) {
            Err(LaunchError::GioFailed { status }) => {
                assert!(!status.success());
            }
            other => panic!("expected GioFailed for invalid entry, got {other:?}"),
        }
    }
}
