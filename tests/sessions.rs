use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn command(dir: &Path, socket: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-floax"));
    command
        .env("HERDR_PLUGIN_STATE_DIR", dir.join("state"))
        .env("HERDR_SOCKET_PATH", dir.join(socket))
        .env("HERDR_WORKSPACE_ID", "w1")
        // Never the developer's own Herdr config or Floax settings.
        .env("HERDR_CONFIG_DIR", dir.join("config"))
        .env("HERDR_PLUGIN_CONFIG_DIR", dir.join("plugin-config"))
        .env("SHELL", dir.join("shell"));
    command
}

fn output(dir: &Path, socket: &str, argument: &str) -> String {
    let output = command(dir, socket).arg(argument).output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[test]
fn live_session_backend_and_names_are_scoped_to_the_server() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    // Only socket metadata is used for namespacing. No Herdr server needed.
    fs::write(dir.join("server-a"), "").unwrap();
    fs::write(dir.join("server-b"), "").unwrap();
    fs::write(dir.join("shell"), "#!/bin/sh\nread -r line\n").unwrap();
    fs::set_permissions(dir.join("shell"), fs::Permissions::from_mode(0o700)).unwrap();

    let a = output(&dir, "server-a", "--session-key");
    assert_eq!(a, output(&dir, "server-a", "--session-key"));
    assert_ne!(a, output(&dir, "server-b", "--session-key"));
    assert_eq!(output(&dir, "server-a", "--session-backend"), "");

    let mut child = command(&dir, "server-a")
        .args(["--session-shell", "plain"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while output(&dir, "server-a", "--session-backend") != "plain" {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("session did not become live");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(output(&dir, "server-b", "--session-backend"), "");
    child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
    assert!(child.wait().unwrap().success());
    // The stale JSON is still there, but it must no longer describe a live shell.
    assert_eq!(output(&dir, "server-a", "--session-backend"), "");
}

#[test]
fn session_runs_herdrs_default_shell_rather_than_the_environments() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    fs::write(dir.join("socket"), "").unwrap();
    for name in ["shell", "configured"] {
        fs::write(
            dir.join(name),
            format!("#!/bin/sh\ntouch '{}/ran-{name}'\n", dir.display()),
        )
        .unwrap();
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let run = || {
        let status = command(&dir, "socket")
            .args(["--session-shell", "plain"])
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    };
    // Without a Herdr config, `$SHELL` runs.
    run();
    assert!(dir.join("ran-shell").exists());
    fs::remove_file(dir.join("ran-shell")).unwrap();
    fs::create_dir_all(dir.join("config")).unwrap();
    fs::write(
        dir.join("config/config.toml"),
        format!(
            "[terminal]\ndefault_shell = '{}'\n",
            dir.join("configured").display()
        ),
    )
    .unwrap();
    run();
    assert!(dir.join("ran-configured").exists());
    assert!(!dir.join("ran-shell").exists());
}

#[test]
fn a_preset_runs_its_command_in_its_own_session() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    fs::write(dir.join("socket"), "").unwrap();
    // The login shell, recording how it was started.
    fs::write(
        dir.join("shell"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}/started'\n",
            dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(dir.join("shell"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(dir.join("plugin-config")).unwrap();
    fs::write(
        dir.join("plugin-config/floax.conf"),
        "preset_2 = lazygit --debug # not a comment\n",
    )
    .unwrap();
    let preset = |preset: &str, argument: &[&str]| {
        command(&dir, "socket")
            .env("HERDR_FLOAX_PRESET", preset)
            .args(argument)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let key = |name: &str| String::from_utf8(preset(name, &["--session-key"]).stdout).unwrap();
    let shell = output(&dir, "socket", "--session-key");
    assert_ne!(key("2"), shell, "a preset has its own session");
    assert_ne!(key("2"), key("3"));
    assert_eq!(key("9").trim(), shell, "not a preset: the shell's session");

    let ran = preset("2", &["--session-shell", "plain"]);
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        fs::read_to_string(dir.join("started")).unwrap().trim(),
        "-l -c lazygit --debug # not a comment"
    );
    // A preset without a command says how to set one, and starts nothing.
    fs::remove_file(dir.join("started")).unwrap();
    let unset = preset("3", &["--session-shell", "plain"]);
    assert!(!unset.status.success());
    let message = String::from_utf8_lossy(&unset.stderr);
    assert!(message.contains("Preset 3 is not set"), "{message}");
    assert!(!dir.join("started").exists());
}

#[test]
fn view_input_eof_does_not_send_eof_to_the_embedded_shell() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(dir.join("socket"), "").unwrap();
    fs::write(
        dir.join("herdr"),
        "#!/bin/sh\nprintf '%s\\n' '{\"result\":{\"pane\":{\"pane_id\":\"w1:p1\",\"terminal_id\":\"t1\"}}}'\n",
    )
    .unwrap();
    fs::set_permissions(dir.join("herdr"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        dir.join("scripts/floating-shell.sh"),
        "exec \"$FLOAX_BIN\" --session-shell plain\n",
    )
    .unwrap();
    fs::write(
        dir.join("shell"),
        "#!/bin/sh\ntouch \"$HERDR_PLUGIN_ROOT/ready\"\nread -r line\ntouch \"$HERDR_PLUGIN_ROOT/exited\"\n",
    )
    .unwrap();
    fs::set_permissions(dir.join("shell"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(Command::new("mkfifo")
        .arg(dir.join("input"))
        .status()
        .unwrap()
        .success());

    // The application keeps a controlling terminal, but its input can close
    // independently, just as it can during Herdr's asynchronous pane teardown.
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new("bash");
    cmd.args(["-c", "exec \"$FLOAX_BIN\" < \"$FLOAX_INPUT\""]);
    for (name, value) in command(&dir, "socket").get_envs() {
        cmd.env(name, value.unwrap());
    }
    cmd.env("FLOAX_BIN", env!("CARGO_BIN_EXE_herdr-floax"));
    cmd.env("FLOAX_INPUT", dir.join("input"));
    cmd.env("HERDR_PLUGIN_ROOT", &dir);
    cmd.env("HERDR_BIN_PATH", dir.join("herdr"));
    cmd.env("HERDR_PANE_ID", "w1:p1");
    cmd.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let input = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("input"))
        .unwrap();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let drain = std::thread::spawn(move || {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dir.join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = dir.join("ready").exists();
    drop(input);
    std::thread::sleep(Duration::from_millis(300));
    let exited = dir.join("exited").exists();
    let _ = child.kill();
    let _ = child.wait();
    drop(pair.master);
    drain.join().unwrap();
    assert!(started, "embedded shell never started");
    assert!(!exited, "view input EOF must not exit the embedded shell");
}

/// `cmd` on a new terminal, with the terminal's output discarded.
fn spawn_on_pty(
    cmd: portable_pty::CommandBuilder,
) -> (
    Box<dyn portable_pty::Child + Send + Sync>,
    Box<dyn portable_pty::MasterPty + Send>,
) {
    use portable_pty::{native_pty_system, PtySize};

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    (child, pair.master)
}

/// The test binary with `command`'s environment, for a terminal.
fn on_pty(dir: &Path, args: &[&str]) -> portable_pty::CommandBuilder {
    let mut cmd = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_herdr-floax"));
    cmd.args(args);
    for (name, value) in command(dir, "socket").get_envs() {
        cmd.env(name, value.unwrap());
    }
    // No profile of the developer's runs in the login shell.
    cmd.env("HOME", dir);
    cmd.env("SHELL", "/bin/sh");
    cmd.env("TERM", "xterm-256color");
    cmd.env("HERDR_BIN_PATH", dir.join("herdr"));
    cmd.cwd(dir);
    cmd
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_command_finishing_in_an_unwatched_shell_shows_a_toast() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    fs::write(dir.join("socket"), "").unwrap();
    // Fake Herdr: the workspace is not focused; toasts are recorded.
    fs::write(
        dir.join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n\
             'workspace list') echo '{{\"result\":{{\"workspaces\":[{{\"workspace_id\":\"w1\",\"label\":\"API\",\"focused\":false}}]}}}}' ;;\n\
             'notification show') echo \"$*\" >> '{}/toasts'; echo '{{\"result\":{{\"type\":\"ok\"}}}}' ;;\n\
             esac\n",
            dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(dir.join("herdr"), fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = on_pty(&dir, &["--session-shell", "plain"]);
    cmd.env("HERDR_FLOAX_NOTIFY_AFTER", "2");
    let (mut child, master) = spawn_on_pty(cmd);
    let mut keys = master.take_writer().unwrap();
    // Too quick to notify, then long enough.
    keys.write_all(b"true\nsleep 4\n").unwrap();
    wait_for("the toast", || dir.join("toasts").exists());
    let toasts = fs::read_to_string(dir.join("toasts")).unwrap();
    assert_eq!(toasts.lines().count(), 1, "{toasts}");
    assert!(
        toasts.contains("sleep finished in API's floating shell after"),
        "{toasts}"
    );
    keys.write_all(b"exit\n").unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn reopening_with_follow_moves_a_waiting_shell_to_the_new_directory() {
    use std::os::unix::fs::symlink;

    let tmux = |tmpdir: &Path, args: &[&str]| -> Option<String> {
        let out = Command::new("tmux")
            .args(["-L", "herdr-floax"])
            .args(args)
            .env("TMUX_TMPDIR", tmpdir)
            .env_remove("TMUX")
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    // The directories tmux reports are resolved.
    let dir = temp.path().canonicalize().unwrap();
    let (first, second) = (dir.join("first"), dir.join("it's second"));
    for path in [
        &first,
        &second,
        &dir.join("scripts"),
        &dir.join("target/release"),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(dir.join("socket"), "").unwrap();
    fs::write(
        dir.join("herdr"),
        "#!/bin/sh\nprintf '%s\\n' '{\"result\":{\"pane\":{\"pane_id\":\"w1:p1\",\"terminal_id\":\"t1\"}}}'\n",
    )
    .unwrap();
    fs::set_permissions(dir.join("herdr"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        dir.join("scripts/floating-shell.sh"),
        include_str!("../scripts/floating-shell.sh"),
    )
    .unwrap();
    symlink(
        env!("CARGO_BIN_EXE_herdr-floax"),
        dir.join("target/release/herdr-floax"),
    )
    .unwrap();
    // A view of the workspace's tmux session, on a private tmux server.
    let view = |cwd: &Path, follow: bool, preset: &str| {
        let mut cmd = on_pty(&dir, &[]);
        cmd.env("HERDR_FLOAX_PRESET_1", "sleep 600");
        if !preset.is_empty() {
            cmd.env("HERDR_FLOAX_PRESET", preset);
        }
        cmd.env("HERDR_PLUGIN_ROOT", &dir);
        cmd.env("HERDR_PANE_ID", "w1:p1");
        cmd.env("HERDR_FLOAX_CWD", cwd);
        cmd.env("TMUX_TMPDIR", &dir);
        cmd.env_remove("TMUX");
        // Only tmux: dtach or abduco would hide what the shell is doing.
        cmd.env("PATH", tmux_only_path(&dir));
        if follow {
            cmd.env("HERDR_FLOAX_FOLLOW", "1");
        }
        spawn_on_pty(cmd)
    };
    let current = || tmux(&dir, &["display-message", "-p", "#{pane_current_path}"]);
    let (mut opened, master) = view(&first, false, "");
    wait_for("the session to start in the first directory", || {
        current().as_deref() == first.to_str()
            && output(&dir, "socket", "--session-backend") == "tmux"
    });
    // Dismissed: the view goes, the session stays.
    let _ = opened.kill();
    let _ = opened.wait();
    drop(master);
    let (mut reopened, _master) = view(&second, true, "");
    wait_for("the shell to follow to the second directory", || {
        current().as_deref() == second.to_str()
    });
    // A shell that is busy is left alone.
    let _ = reopened.kill();
    let _ = reopened.wait();
    tmux(&dir, &["send-keys", "sleep 30", "Enter"]).unwrap();
    wait_for("the command to start", || {
        tmux(&dir, &["display-message", "-p", "#{pane_current_command}"]).as_deref()
            == Some("sleep")
    });
    let (mut busy, _master) = view(&first, true, "");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(current().as_deref(), second.to_str());
    let _ = busy.kill();
    let _ = busy.wait();
    // A preset's view gets a tmux session of its own, beside the shell's.
    let of_preset = |argument: &str| {
        let out = command(&dir, "socket")
            .env("HERDR_FLOAX_PRESET", "1")
            .env("TMUX_TMPDIR", &dir)
            .env_remove("TMUX")
            .arg(argument)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let (mut preset, _master) = view(&first, false, "1");
    let session = format!("={}", of_preset("--session-key"));
    wait_for("the preset's session", || {
        tmux(&dir, &["has-session", "-t", &session]).is_some()
            && of_preset("--session-backend") == "tmux"
    });
    assert_eq!(output(&dir, "socket", "--session-backend"), "tmux");
    let _ = preset.kill();
    let _ = preset.wait();
    tmux(&dir, &["kill-server"]);
}

/// A `PATH` directory with `tmux` and the basics, but no other multiplexer.
/// It is the whole `PATH` wherever the login shell's profile sets none, as
/// on Linux, so it holds every command the test runs.
fn tmux_only_path(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::symlink;

    let bin = dir.join("bin");
    if !bin.exists() {
        fs::create_dir_all(&bin).unwrap();
        for tool in ["tmux", "bash", "sh", "env", "ps", "lsof", "sleep"] {
            let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|path| path.join(tool))
                .find(|path| path.exists());
            if let Some(found) = found {
                symlink(found, bin.join(tool)).unwrap();
            }
        }
    }
    bin
}

// Real Herdr is needed: a mocked zoom response cannot reproduce the host's
// asynchronous split teardown. Run with `cargo test --test sessions -- --ignored`.
#[test]
#[ignore = "requires herdr on PATH; starts an isolated server and PTY client"]
fn picker_keeps_selected_pane_fullscreen_after_teardown() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use serde_json::Value;
    use std::os::unix::fs::symlink;

    struct Server {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        stop: Command,
    }
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.stop.output();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let plugin = dir.join("plugin");
    fs::create_dir_all(plugin.join("target/release")).unwrap();
    fs::create_dir_all(plugin.join("scripts")).unwrap();
    fs::write(
        plugin.join("herdr-plugin.toml"),
        include_str!("../herdr-plugin.toml"),
    )
    .unwrap();
    symlink(
        env!("CARGO_BIN_EXE_herdr-floax"),
        plugin.join("target/release/herdr-floax"),
    )
    .unwrap();
    // Use a plain shell so this test needs no multiplexer and leaves no detached
    // shells behind. Selecting an open view exercises the same teardown race.
    fs::write(
        plugin.join("scripts/floating-shell.sh"),
        "exec \"$HERDR_PLUGIN_ROOT/target/release/herdr-floax\" --session-shell plain\n",
    )
    .unwrap();
    let herdr = || {
        let mut command = Command::new("herdr");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("HERDR_") {
                command.env_remove(name);
            }
        }
        command
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("HERDR_CONFIG_PATH", dir.join("config/herdr/config.toml"))
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color");
        command
    };
    let api = |args: &[&str]| -> Value {
        let out = herdr().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        // send-keys returns plain text; inventory/layout return JSON.
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or(Value::Null)["result"].clone()
    };
    api(&["plugin", "link", plugin.to_str().unwrap()]);
    // This covers split views. On Herdr 0.7.4+, `auto` would open popups.
    let config_dir = herdr()
        .args(["plugin", "config-dir", "herdr-floax"])
        .output()
        .unwrap();
    assert!(config_dir.status.success(), "{config_dir:?}");
    let config_dir = std::path::PathBuf::from(String::from_utf8(config_dir.stdout).unwrap().trim());
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("floax.conf"), "mode = split\n").unwrap();
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new("herdr");
    for (name, value) in herdr().get_envs() {
        if let Some(value) = value {
            cmd.env(name, value);
        } else {
            cmd.env_remove(name);
        }
    }
    let mut stop = herdr();
    stop.args(["server", "stop"]);
    let _server = Server {
        child: pair.slave.spawn_command(cmd).unwrap(),
        stop,
    };
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let drain = std::thread::spawn(move || {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    let wait = |check: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < deadline, "Herdr state did not converge");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait(&mut || {
        herdr()
            .args(["pane", "list"])
            .output()
            .unwrap()
            .status
            .success()
    });
    api(&[
        "workspace",
        "create",
        "--cwd",
        dir.to_str().unwrap(),
        "--focus",
    ]);
    let find = |label: &str| -> Option<String> {
        api(&["pane", "list"])["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["label"] == label)
            .map(|p| p["pane_id"].as_str().unwrap().to_owned())
    };
    api(&["plugin", "action", "invoke", "herdr-floax.toggle"]);
    wait(&mut || find("⌂ floax").is_some());
    let floating = find("⌂ floax").unwrap();
    api(&["plugin", "action", "invoke", "herdr-floax.instances"]);
    wait(&mut || find("Floax instances").is_some());
    let picker = find("Floax instances").unwrap();
    api(&[
        "pane",
        "wait-output",
        &picker,
        "--match",
        "running sessions",
        "--timeout",
        "5000",
    ]);
    // Refresh in case the first inventory preceded shell startup.
    api(&["pane", "send-keys", &picker, "r"]);
    api(&[
        "pane",
        "wait-output",
        &picker,
        "--match",
        "1 running sessions",
        "--timeout",
        "5000",
    ]);
    api(&["pane", "send-keys", &picker, "Enter"]);
    wait(&mut || find("Floax instances").is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let layout = api(&["pane", "layout", "--pane", &floating]);
        if layout["layout"]["zoomed"] == true && layout["layout"]["focused_pane_id"] == floating {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Selected Floax must remain fullscreen after picker removal: {layout}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(_server);
    drop(pair.master);
    drain.join().unwrap();
}

// Real Herdr is needed: it validates the manifest's preset actions and
// passes the opener's environment to the view. Run with
// `cargo test --test sessions -- --ignored`.
#[test]
#[ignore = "requires herdr on PATH; starts an isolated server and PTY client"]
fn a_preset_opens_its_own_view_beside_the_shells_in_real_herdr() {
    use serde_json::Value;
    use std::os::unix::fs::symlink;

    struct Server {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        stop: Command,
    }
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.stop.output();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let plugin = dir.join("plugin");
    fs::create_dir_all(plugin.join("target/release")).unwrap();
    fs::create_dir_all(plugin.join("scripts")).unwrap();
    fs::write(
        plugin.join("herdr-plugin.toml"),
        include_str!("../herdr-plugin.toml"),
    )
    .unwrap();
    symlink(
        env!("CARGO_BIN_EXE_herdr-floax"),
        plugin.join("target/release/herdr-floax"),
    )
    .unwrap();
    // Plain sessions: no multiplexer needed, and none left behind.
    fs::write(
        plugin.join("scripts/floating-shell.sh"),
        "exec \"$HERDR_PLUGIN_ROOT/target/release/herdr-floax\" --session-shell plain\n",
    )
    .unwrap();
    let herdr = || {
        let mut command = Command::new("herdr");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("HERDR_") {
                command.env_remove(name);
            }
        }
        command
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("HERDR_CONFIG_PATH", dir.join("config/herdr/config.toml"))
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color");
        command
    };
    let api = |args: &[&str]| -> Value {
        let out = herdr().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or(Value::Null)["result"].clone()
    };
    api(&["plugin", "link", plugin.to_str().unwrap()]);
    let config_dir = herdr()
        .args(["plugin", "config-dir", "herdr-floax"])
        .output()
        .unwrap();
    assert!(config_dir.status.success(), "{config_dir:?}");
    let config_dir = std::path::PathBuf::from(String::from_utf8(config_dir.stdout).unwrap().trim());
    fs::create_dir_all(&config_dir).unwrap();
    // Split views are panes, which the API can list. Preset 2 is unset.
    fs::write(
        config_dir.join("floax.conf"),
        "mode = split\npreset_1 = sleep 600\n",
    )
    .unwrap();
    let mut cmd = portable_pty::CommandBuilder::new("herdr");
    for (name, value) in herdr().get_envs() {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        }
    }
    let mut stop = herdr();
    stop.args(["server", "stop"]);
    let (child, master) = spawn_on_pty(cmd);
    let _server = Server { child, stop };
    wait_for("the Herdr server", || {
        herdr()
            .args(["pane", "list"])
            .output()
            .unwrap()
            .status
            .success()
    });
    api(&[
        "workspace",
        "create",
        "--cwd",
        dir.to_str().unwrap(),
        "--focus",
    ]);
    let labelled = |label: &str| -> Vec<String> {
        api(&["pane", "list"])["panes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["label"] == label)
            .map(|p| p["pane_id"].as_str().unwrap().to_owned())
            .collect()
    };
    api(&["plugin", "action", "invoke", "herdr-floax.toggle"]);
    wait_for("the shell's view", || labelled("⌂ floax").len() == 1);
    // The preset gets a view of its own; the shell's plain session would
    // end with its view, so that one stays.
    api(&["plugin", "action", "invoke", "herdr-floax.preset-1"]);
    wait_for("the preset's view", || labelled("⌂ floax").len() == 2);
    // Pressed again from its own view, it dismisses only that view.
    api(&["plugin", "action", "invoke", "herdr-floax.preset-1"]);
    wait_for("the preset's view to close", || {
        labelled("⌂ floax").len() == 1
    });
    api(&["plugin", "action", "invoke", "herdr-floax.preset-1"]);
    wait_for("the preset's view to reopen", || {
        labelled("⌂ floax").len() == 2
    });
    api(&["plugin", "action", "invoke", "herdr-floax.instances"]);
    wait_for("the picker", || labelled("Floax instances").len() == 1);
    let picker = labelled("Floax instances").remove(0);
    for text in ["running sessions", "preset 1: sleep 600"] {
        // Refresh in case the first inventory preceded a session's start.
        api(&["pane", "send-keys", &picker, "r"]);
        api(&[
            "pane",
            "wait-output",
            &picker,
            "--match",
            text,
            "--timeout",
            "5000",
        ]);
    }
    api(&[
        "pane",
        "wait-output",
        &picker,
        "--match",
        "2 running sessions",
        "--timeout",
        "5000",
    ]);

    // Popup mode, in a fresh workspace. Herdr has one popup, so the shell's
    // replaces the preset's, as its binding does from inside that popup.
    fn find(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
        fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                find(&path, name)
            } else {
                (entry.file_name() == name).then_some(path)
            }
        })
    }
    let popup = || -> Value {
        find(&dir.join("state"), "popup.json")
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    };
    fs::write(
        config_dir.join("floax.conf"),
        "mode = popup\npreset_1 = sleep 600\n",
    )
    .unwrap();
    api(&[
        "workspace",
        "create",
        "--cwd",
        dir.to_str().unwrap(),
        "--focus",
    ]);
    api(&["plugin", "action", "invoke", "herdr-floax.preset-1"]);
    wait_for("the preset's popup", || popup()["preset"] == "1");
    let workspace = popup()["workspace_id"].clone();
    api(&["plugin", "action", "invoke", "herdr-floax.toggle"]);
    wait_for("the shell's popup to replace it", || {
        let popup = popup();
        popup["preset"] == "" && popup["workspace_id"] == workspace
    });
    drop(_server);
    drop(master);
}

#[test]
fn navigation_helper_errors_are_plain_messages_for_the_picker() {
    // The picker shows this stderr as its status line.
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-floax"))
        .args(["--finish-popup-navigation", "w1", "/tmp", ""])
        .env_remove("HERDR_SOCKET_PATH")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "environment variable not found"
    );
}
