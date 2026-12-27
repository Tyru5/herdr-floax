//! Finish notifications. The session supervisor shares the session's
//! terminal with its login shell, so it can tell when that shell hands the
//! terminal to a command and when it takes it back: the terminal's foreground
//! process group is the command's while it runs, and the shell's at its
//! prompt. No shell integration is involved.
//!
//! When a command that ran long enough finishes in a shell nobody is looking
//! at, the supervisor shows a Herdr toast. Only the session's first shell is
//! watched: tmux windows added later have no supervisor.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How often the foreground process group is checked.
const POLL: Duration = Duration::from_secs(1);
/// A command's name is looked up once it has been seen running this long,
/// so quick commands cost nothing.
const NAME_AFTER: Duration = Duration::from_secs(1);

/// A command that returned the terminal to the shell.
#[derive(Debug, PartialEq, Eq)]
pub struct Finished {
    pub name: Option<String>,
    pub ran: Duration,
}

struct Run {
    since: Instant,
    pgid: i32,
    name: Option<String>,
    named: bool,
    /// When the shell was first seen back in the foreground.
    ended: Option<Instant>,
}

/// Follows one shell's foreground commands from periodic observations.
#[derive(Default)]
pub struct Tracker {
    run: Option<Run>,
}

impl Tracker {
    /// The command whose name should be looked up now, if any.
    pub fn unnamed(&self, now: Instant) -> Option<i32> {
        let run = self.run.as_ref()?;
        (!run.named && run.ended.is_none() && now.duration_since(run.since) >= NAME_AFTER)
            .then_some(run.pgid)
    }

    pub fn set_name(&mut self, name: Option<String>) {
        if let Some(run) = &mut self.run {
            run.name = name;
            run.named = true;
        }
    }

    /// One observation: `foreground` is the terminal's foreground process
    /// group and `shell` the shell's own. Returns a run once the shell has
    /// held the terminal for two observations in a row, so `a && b` is one
    /// run even when the gap between the two is seen.
    pub fn observe(&mut self, foreground: i32, shell: i32, now: Instant) -> Option<Finished> {
        // No terminal, or the shell is gone: nothing to learn.
        if foreground <= 0 || shell <= 0 {
            return None;
        }
        if foreground != shell {
            let run = self.run.get_or_insert(Run {
                since: now,
                pgid: foreground,
                name: None,
                named: false,
                ended: None,
            });
            run.ended = None;
            // The next command of a list: name the one that finishes last.
            if run.pgid != foreground {
                (run.pgid, run.name, run.named) = (foreground, None, false);
            }
            return None;
        }
        let run = self.run.as_mut()?;
        let Some(ended) = run.ended else {
            run.ended = Some(now);
            return None;
        };
        let run = self.run.take()?;
        Some(Finished {
            name: run.name,
            ran: ended.duration_since(run.since),
        })
    }
}

/// The name of the process leading group `pgid`, without its directory.
fn command_name(pgid: i32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", "comm=", "-p", &pgid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text.trim().rsplit('/').next()?.trim_start_matches('-');
    (!name.is_empty()).then(|| name.to_string())
}

/// `45s`, `2m 10s`, or `1h 03m`.
pub fn duration_text(ran: Duration) -> String {
    let secs = ran.as_secs();
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

/// The toast for a finished run in `workspace`'s floating shell.
pub fn message(finished: &Finished, workspace: &str) -> String {
    format!(
        "{} finished in {workspace}'s floating shell after {}",
        finished.name.as_deref().unwrap_or("A command"),
        duration_text(finished.ran)
    )
}

/// Watches `shell_pid`'s terminal, which is this process's standard input,
/// until the process exits. `finished` gets each run that ended.
pub fn spawn(shell_pid: i32, mut finished: impl FnMut(Finished) + Send + 'static) {
    std::thread::spawn(move || {
        let mut tracker = Tracker::default();
        loop {
            std::thread::sleep(POLL);
            let now = Instant::now();
            // SAFETY: both calls only read process state.
            let (foreground, shell) = unsafe { (libc::tcgetpgrp(0), libc::getpgid(shell_pid)) };
            if let Some(done) = tracker.observe(foreground, shell, now) {
                finished(done);
            }
            if let Some(pgid) = tracker.unnamed(now) {
                tracker.set_name(command_name(pgid));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHELL: i32 = 100;

    #[test]
    fn a_run_finishes_once_the_shell_holds_the_terminal_twice() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut t = Tracker::default();
        assert_eq!(t.observe(SHELL, SHELL, at(0)), None, "idle shell");
        assert_eq!(t.observe(200, SHELL, at(1)), None);
        assert_eq!(t.unnamed(at(1)), None, "too quick to be worth naming");
        assert_eq!(t.unnamed(at(2)), Some(200));
        t.set_name(Some("cargo".into()));
        assert_eq!(t.unnamed(at(4)), None, "looked up once");
        assert_eq!(t.observe(200, SHELL, at(30)), None);
        assert_eq!(t.observe(SHELL, SHELL, at(31)), None, "may be a gap");
        assert_eq!(
            t.observe(SHELL, SHELL, at(32)),
            Some(Finished {
                name: Some("cargo".into()),
                ran: Duration::from_secs(30),
            })
        );
        assert_eq!(t.observe(SHELL, SHELL, at(33)), None, "reported once");
    }

    #[test]
    fn a_command_list_is_one_run_named_after_its_last_command() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut t = Tracker::default();
        t.observe(200, SHELL, at(0));
        t.set_name(Some("make".into()));
        // The gap between `make` and `make test` is seen, then closes.
        assert_eq!(t.observe(SHELL, SHELL, at(10)), None);
        assert_eq!(t.observe(300, SHELL, at(11)), None);
        assert_eq!(t.unnamed(at(12)), Some(300), "the new command is unnamed");
        assert_eq!(t.observe(SHELL, SHELL, at(20)), None);
        assert_eq!(
            t.observe(SHELL, SHELL, at(21)),
            Some(Finished {
                name: None,
                ran: Duration::from_secs(20),
            })
        );
    }

    #[test]
    fn nothing_is_learned_without_a_terminal_or_a_shell() {
        let now = Instant::now();
        let mut t = Tracker::default();
        assert_eq!(t.observe(-1, SHELL, now), None);
        assert_eq!(t.observe(200, -1, now), None);
        assert_eq!(t.unnamed(now + NAME_AFTER), None);
    }

    #[test]
    fn messages_name_the_command_workspace_and_duration() {
        assert_eq!(duration_text(Duration::from_secs(45)), "45s");
        assert_eq!(duration_text(Duration::from_secs(130)), "2m 10s");
        assert_eq!(duration_text(Duration::from_secs(3780)), "1h 03m");
        let named = Finished {
            name: Some("cargo".into()),
            ran: Duration::from_secs(130),
        };
        assert_eq!(
            message(&named, "API"),
            "cargo finished in API's floating shell after 2m 10s"
        );
        let unnamed = Finished {
            name: None,
            ran: Duration::from_secs(5),
        };
        assert!(message(&unnamed, "w1").starts_with("A command finished"));
    }
}
