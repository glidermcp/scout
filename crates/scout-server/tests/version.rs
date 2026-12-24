use assert_cmd::Command;

#[test]
fn help_exits_without_starting_the_server() {
    Command::cargo_bin("scout")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("--find-budget <N|Nms|Ns|0>"));
}

#[test]
fn invalid_limits_fail_before_server_start() {
    for args in [
        vec!["--find-budget", "-1"],
        vec!["--take-max"],
        vec!["--parse-cap", "0"],
        vec!["--load", "low", "--load", "high"],
    ] {
        Command::cargo_bin("scout")
            .unwrap()
            .args(args)
            .assert()
            .failure()
            .stderr(predicates::str::contains("scout:"));
    }
}

#[test]
fn version_flag_prints_workspace_version() {
    let expected = format!("scout {}\n", env!("CARGO_PKG_VERSION"));
    Command::cargo_bin("scout")
        .expect("scout binary builds")
        .arg("--version")
        .assert()
        .success()
        .stdout(expected);
}

#[test]
fn closed_stdin_fails_initialize_gracefully() {
    // With no args scout starts the MCP stdio server; assert_cmd closes
    // stdin, so initialize must fail with a clear message and a nonzero
    // exit — never a hang or a panic.
    Command::cargo_bin("scout")
        .expect("scout binary builds")
        .env("DO_NOT_TRACK", "1")
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .failure()
        .stderr(predicates::str::contains("MCP initialize failed"));
}

#[test]
fn unknown_argument_names_supported_flags() {
    Command::cargo_bin("scout")
        .expect("scout binary builds")
        .arg("--bogus")
        .assert()
        .failure()
        .stderr(predicates::str::contains("--root"));
}
