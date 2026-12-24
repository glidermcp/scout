//! Real-process checks with pipes held open, so EOF cannot explain shutdown.
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

// Re-execute this test as the parent. Its child inherits the outer test's pipes.
#[test]
fn parent_fixture() {
    let Some(root) = std::env::var_os("SCOUT_LIFECYCLE_PARENT_FIXTURE") else {
        return;
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_scout"))
        .args(["--no-telemetry", "--root"])
        .arg(root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let _ = child.wait();
}

#[test]
fn parent_exit_stops_scout_even_when_another_process_owns_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "parent_fixture", "--nocapture"])
        .env("SCOUT_LIFECYCLE_PARENT_FIXTURE", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = parent.stdin.take().unwrap();
    let stdout = parent.stdout.take().unwrap();
    let stderr = parent.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let (err_tx, err_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            if err_tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    writeln!(input, "{}", serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"lifecycle-test","version":"1"}}})).unwrap();
    input.flush().unwrap();
    // Ignore the test harness banner; only the child's JSON response proves readiness.
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("Scout initialized");
        if serde_json::from_str::<serde_json::Value>(&line).is_ok_and(|v| v["id"] == 1) {
            break;
        }
    }
    writeln!(
        input,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    input.flush().unwrap();
    parent.kill().unwrap();
    parent.wait().unwrap();
    let bound = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match rx.recv_timeout(bound.saturating_duration_since(std::time::Instant::now())) {
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(error) => panic!("Scout retained stdout after its parent exited: {error}"),
            Ok(_) => {}
        }
    }
    let mut errors = Vec::new();
    loop {
        match err_rx.recv_timeout(bound.saturating_duration_since(std::time::Instant::now())) {
            Ok(line) => errors.push(line),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(error) => panic!("Scout retained stderr after its parent exited: {error}"),
        }
    }
    assert!(
        errors
            .iter()
            .any(|line| line.contains("the parent process exited")),
        "{errors:?}"
    );
    drop(input); // Keep the write end alive until after Scout exits.
}

#[test]
fn idle_timeout_also_bounds_a_missing_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_scout"))
        .args(["--no-telemetry", "--idle-timeout-secs", "1", "--root"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let bound = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if std::time::Instant::now() > bound {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the idle server retained an open stdin before initialize");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(input);
}
