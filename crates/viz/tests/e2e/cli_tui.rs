//! CLI thread commands, completions, autostart, and PTY TUI terminal
//! restoration.

use crate::support::*;

/// The CLI launches, steers, waits for, and manages a thread under
/// idempotency keys, reporting each wait as a machine-readable outcome.
#[tokio::test]
async fn the_cli_drives_a_thread_with_keys_and_outcomes() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let launch = ["thread", "new", "--json", "--key", "cli-launch", "hello"];
        let (_, first) = daemon.cli_json(&launch).await?;
        let (_, again) = daemon.cli_json(&launch).await?;
        ensure!(
            first == again && first["key"] == "cli-launch",
            "a repeated key launched again: {first} {again}"
        );
        let thread = first["thread"].as_str().context("no thread")?.to_owned();
        let run = first["run"].as_str().context("no run")?.to_owned();
        let (_, waited) = daemon
            .cli_json(&["thread", "wait", "--json", &thread, "--run", &run])
            .await?;
        ensure!(
            waited["outcome"] == "completed" && waited["answer"] == "echo: hello",
            "the run did not complete: {waited}"
        );
        // A run that does not exist, or that belongs to another thread, is not
        // found rather than an idle thread.
        let (_, other) = daemon
            .cli_json(&["thread", "new", "--json", "other"])
            .await?;
        let other = other["thread"].as_str().context("no thread")?.to_owned();
        let unknown = RunId::new().to_string();
        for (target, missing) in [(&thread, &unknown), (&other, &run)] {
            let (code, waited) = daemon
                .cli_json(&["thread", "wait", "--json", target, "--run", missing])
                .await?;
            ensure!(
                code == Some(EXIT_NOT_FOUND) && waited["outcome"] == "not_found",
                "a missing run was not reported: {code:?} {waited}"
            );
        }
        manage_a_thread_through_the_cli(&daemon, &thread).await
    })
    .await;
    stop(&mut server).await?;
    result.context("CLI thread test timed out")?
}

/// Shell completion offers live values for what each argument names: a
/// thread's ID, a harness, and the environment of `--on`.
#[tokio::test]
async fn completion_offers_live_values_by_argument() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, launched) = daemon.cli_json(&["thread", "new", "--json"]).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        for (words, wanted) in [
            (&["viz", "thread", "show", ""][..], thread.as_str()),
            (&["viz", "harness", "options", ""][..], "echo"),
            (&["viz", "thread", "list", "--on", ""][..], "smoke"),
        ] {
            let output = viz_command()
                .arg("--")
                .args(words)
                .env("COMPLETE", "nushell")
                .env("VIZ_SOCKET", daemon.socket.as_path())
                .env("HOME", daemon.root.path())
                .output()
                .await?;
            let records: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
                .with_context(|| String::from_utf8_lossy(&output.stderr).into_owned())?;
            ensure!(
                records.iter().any(|record| record["value"] == wanted),
                "completing {words:?} did not offer {wanted}: {records:?}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("completion test timed out")?
}

/// The CLI launches, sends, and waits, and a wait outlives the server it
/// waits on: it reconnects across a restart, follows the interrupted turn
/// into its continuation, and prints that answer.
#[tokio::test]
async fn a_cli_wait_reconnects_across_a_server_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let (_, launched) = daemon
            .cli_json(&["thread", "new", "--json", "durable"])
            .await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let first = daemon.cli(&["thread", "wait", &thread]).await?;
        ensure!(first.trim() == "echo: durable", "{first:?}");
        let release = daemon.root.path().join("release");
        let hold = format!("hold {}", release.display());
        daemon.cli(&["thread", "send", &thread, &hold]).await?;
        while !release.with_extension("started").exists() {
            time::sleep(Duration::from_millis(25)).await;
        }
        let wait = ["thread", "wait", "--json", &thread];
        let waiting = daemon.cli_status(&wait);
        tokio::pin!(waiting);
        tokio::select! {
            output = &mut waiting => bail!("the wait returned while the turn was held: {output:?}"),
            () = time::sleep(Duration::from_millis(500)) => {}
        }
        terminate(&mut server, &mut client).await?;
        // The harness from before the restart may still be holding.
        fs::write(&release, "")?;
        server = daemon.spawn()?;
        let output = waiting.await?;
        let waited: serde_json::Value = serde_json::from_slice(&output.stdout)
            .with_context(|| String::from_utf8_lossy(&output.stderr).into_owned())?;
        ensure!(
            output.status.success()
                && waited["outcome"] == "completed"
                && waited["answer"]
                    .as_str()
                    .is_some_and(|answer| answer.ends_with("Continue from where you left off.")),
            "the wait did not follow the turn across the restart: {waited}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("CLI wait across restart timed out")?
}

/// Waiting on a thread stops on its question, naming the request the user
/// answers by ID, and on a timeout, each with its own exit status.
#[tokio::test]
async fn a_thread_wait_reports_questions_and_timeouts() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, launched) = daemon.cli_json(&["thread", "new", "--json", "ask"]).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let (code, asked) = daemon
            .cli_json(&["thread", "wait", "--json", &thread])
            .await?;
        ensure!(
            code == Some(EXIT_QUESTION) && asked["message"] == "Which color?",
            "the wait did not stop on the question: {asked}"
        );
        let request = asked["request"].as_str().context("no request ID")?;
        let wrong = HarnessRequestId::new().to_string();
        let refused = daemon
            .cli_status(&["thread", "answer", &thread, "--request", &wrong, "red"])
            .await?;
        ensure!(refused.status.code() == Some(EXIT_NOT_FOUND), "{refused:?}");
        daemon
            .cli(&["thread", "answer", &thread, "--request", request, "teal"])
            .await?;
        let answered = daemon.cli(&["thread", "wait", &thread]).await?;
        ensure!(answered.trim() == "echo: color teal", "{answered:?}");
        let release = daemon.root.path().join("release");
        let hold = format!("hold {}", release.display());
        daemon.cli(&["thread", "send", &thread, &hold]).await?;
        let (code, waited) = daemon
            .cli_json(&["thread", "wait", "--json", "--timeout", "1", &thread])
            .await?;
        ensure!(
            code == Some(EXIT_TIMED_OUT) && waited["outcome"] == "timed_out",
            "the wait did not time out: {waited}"
        );
        fs::write(&release, "")?;
        ensure!(
            daemon
                .cli(&["thread", "wait", &thread])
                .await?
                .contains("echo: hold")
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("thread wait outcome test timed out")?
}

/// A client that finds no server on this machine starts one, so opening viz
/// is all it takes after a reboot; the started server outlives the client.
#[tokio::test]
async fn a_client_starts_the_server() -> Result<()> {
    let daemon = Daemon::new()?;
    let output = viz_command()
        .arg("--config")
        .arg(&daemon.config)
        .args(["thread", "list"])
        .env(
            "PATH",
            env::var_os("PATH").context("Python 3 must be on PATH")?,
        )
        .env("HOME", daemon.root.path())
        .env("XDG_CONFIG_HOME", daemon.root.path())
        .env("XDG_STATE_HOME", daemon.root.path())
        .env("XDG_RUNTIME_DIR", daemon.root.path())
        .env("TMPDIR", daemon.root.path())
        .stdin(Stdio::null())
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "the client did not start a server: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server = tokio::net::UnixStream::connect(&daemon.socket)
        .await
        .context("the started server stopped with its client")?;
    let pid = server
        .peer_cred()?
        .pid()
        .context("the server's pid is unknown")?;
    drop(server);
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .await?;
    ensure!(status.success(), "kill -TERM failed: {status}");
    Ok(())
}

/// While the TUI owns the terminal, its diagnostics go to a log file: the
/// screen shows only the TUI, and the log holds what it reported.
#[cfg(feature = "tui")]
#[tokio::test]
async fn tui_diagnostics_go_to_a_log_while_it_owns_the_terminal() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    connect(&mut server, &daemon.endpoint()).await?;
    let state = daemon.root.path().join("tui-state");
    let pty = Pty::open(100, 30)?;
    let mut screen = pty.screen()?;
    let mut tui = viz_command()
        .current_dir(daemon.root.path())
        .env("VIZ_SOCKET", daemon.socket.as_path())
        .env("HOME", daemon.root.path())
        .env("XDG_CONFIG_HOME", daemon.root.path())
        .env("XDG_STATE_HOME", &state)
        .env("TERM", "xterm-256color")
        .env("RUST_LOG", "viz_rpc=debug")
        .stdin(pty.terminal()?)
        .stdout(pty.terminal()?)
        .stderr(pty.terminal()?)
        .kill_on_drop(true)
        .spawn()
        .context("starting the TUI")?;
    let mut seen = Vec::new();
    until_shown(&mut screen, &mut seen, "Ask anything").await?;
    pty.type_keys(b"\x04")?;
    let status = time::timeout(Duration::from_secs(10), tui.wait()).await??;
    ensure!(status.success(), "the TUI exited with {status}");
    let shown = String::from_utf8_lossy(&seen);
    ensure!(
        !shown.contains("connected to viz server"),
        "a diagnostic reached the screen: {shown}"
    );
    let log = fs::read_to_string(state.join("viz/logs/tui.log"))?;
    ensure!(
        log.contains("connected to viz server"),
        "the log lacks the connection diagnostic: {log}"
    );
    stop(&mut server).await
}

/// Hang up only the display after a frame. The input terminal stays open
/// so we can inspect its line discipline after the failed redraw.
#[cfg(feature = "tui")]
#[tokio::test]
async fn tui_restores_input_after_display_write_failure() -> Result<()> {
    use std::io::Read as _;

    use rustix::termios::tcgetattr;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    connect(&mut server, &daemon.endpoint()).await?;
    let input = Pty::open(100, 30)?;
    let display = Pty::open(100, 30)?;
    let original = tcgetattr(&input.master)?;
    let mut tui = viz_command()
        .current_dir(daemon.root.path())
        .env("VIZ_SOCKET", daemon.socket.as_path())
        .env("HOME", daemon.root.path())
        .env("TERM", "xterm-256color")
        .stdin(input.terminal()?)
        .stdout(display.terminal()?)
        .stderr(input.terminal()?)
        .kill_on_drop(true)
        .spawn()?;
    let mut screen = input.screen()?;
    let frame = tokio::task::spawn_blocking(move || -> Result<fs::File> {
        let mut master = display.master;
        let mut seen = Vec::new();
        let mut buf = [0; 4096];
        while !String::from_utf8_lossy(&seen).contains("Ask anything") {
            let n = master.read(&mut buf)?;
            ensure!(n > 0);
            seen.extend_from_slice(&buf[..n]);
        }
        Ok(master)
    });
    let master = time::timeout(Duration::from_secs(15), frame).await???;
    ensure!(tcgetattr(&input.master)?.local_modes != original.local_modes);
    drop(master);
    input.type_keys(b"x")?;
    let status = time::timeout(Duration::from_secs(10), tui.wait()).await??;
    ensure!(!status.success());
    ensure!(
        tcgetattr(&input.master)?.local_modes == original.local_modes,
        "raw mode leaked"
    );
    until_shown(&mut screen, &mut Vec::new(), "\x1b[?25h").await?;
    stop(&mut server).await
}

/// Runs the real `viz` binary with an isolated home and no server config.
fn isolated_viz_command(home: &Path) -> Command {
    let mut command = viz_command();
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_STATE_HOME", home)
        .env("XDG_RUNTIME_DIR", home);
    command
}

/// Nushell gets JSON records for subcommands, with their descriptions, from
/// the same command tree the other shells complete.
#[tokio::test]
async fn nushell_completion_returns_subcommand_records() -> Result<()> {
    let home = tempfile::tempdir()?;
    let output = isolated_viz_command(home.path())
        .arg("--")
        .args(["viz", "thread", "se"])
        .env("COMPLETE", "nushell")
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "completion failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let records: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)?;
    let values: Vec<_> = records
        .iter()
        .filter_map(|record| record["value"].as_str())
        .collect();
    ensure!(
        values == ["send", "search"],
        "unexpected completion records: {records:?}"
    );
    ensure!(
        records.iter().all(|record| {
            record["description"]
                .as_str()
                .is_some_and(|description| !description.is_empty())
        }),
        "a completion record had no description: {records:?}"
    );
    Ok(())
}

/// Every command `viz schema --json` names is one the real binary has: running
/// it with `--help` builds its parser and succeeds.
#[tokio::test]
async fn schema_json_commands_all_accept_help() -> Result<()> {
    let home = tempfile::tempdir()?;
    let schema = isolated_viz_command(home.path())
        .args(["schema", "--json"])
        .output()
        .await?;
    ensure!(
        schema.status.success(),
        "viz schema --json failed: {}",
        String::from_utf8_lossy(&schema.stderr)
    );
    let operations: Vec<serde_json::Value> = serde_json::from_slice(&schema.stdout)?;
    let mut commands = Vec::new();
    for operation in &operations {
        let Some(command) = operation["command"].as_str() else {
            continue;
        };
        let words: Vec<_> = command.split_whitespace().collect();
        ensure!(
            words.first() == Some(&"viz"),
            "schema command {command:?} does not start with viz"
        );
        let output = isolated_viz_command(home.path())
            .args(&words[1..])
            .arg("--help")
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "`{command} --help` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        commands.push(command.to_owned());
    }
    ensure!(!commands.is_empty(), "viz schema --json listed no commands");
    Ok(())
}
