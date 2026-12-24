//! End-to-end MCP tests: spawn the real `scout` binary, speak JSON-RPC over
//! stdio, and pin the architecture spec's invariants at the wire level.
//! (The first stdio-level MCP harness in the portfolio.)

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a request waits for its response on a developer machine.
const READ_TIMEOUT_LOCAL: Duration = Duration::from_secs(30);

/// The same wait on the contended host.
///
/// Scout CI runs on one physical machine carrying twelve runner services across
/// three repositories (AGENTS.md, "CI Runner Topology"), so a test that spawns
/// two servers competes with whatever else builds. `two_servers_on_one_
/// workspace_leave_a_loadable_store` failed three times in two days on that
/// contention alone, each time needing a log read to tell it from a real hang
///. The tight value stays everywhere else, because a machine that
/// takes 30 s to answer really is broken.
const READ_TIMEOUT_CONTENDED: Duration = Duration::from_secs(120);

/// Override for either: `SCOUT_E2E_TIMEOUT_SECS=300 cargo test`.
const TIMEOUT_ENV: &str = "SCOUT_E2E_TIMEOUT_SECS";

/// True on the shared machine the long wait was measured on.
///
/// Keyed on the runner application's own `RUNNER_ENVIRONMENT`, not on `CI`: the
/// hosted macOS runner sets `CI` too and has none of this contention, so `CI`
/// gave it a 120 s ceiling it never needed. An unset variable under `CI` is
/// read as the contended host on purpose — that wrong guess costs a slow
/// failing run, and the other one brings back the flake.
fn on_contended_host() -> bool {
    contended(
        std::env::var("RUNNER_ENVIRONMENT").ok().as_deref(),
        std::env::var_os("CI").is_some(),
    )
}

/// The mapping alone, so a test can check it without the ambient environment.
fn contended(runner: Option<&str>, ci: bool) -> bool {
    match runner {
        Some("self-hosted") => true,
        Some(_) => false,
        None => ci,
    }
}

fn read_timeout() -> Duration {
    if let Some(secs) = std::env::var(TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_secs(secs);
    }
    if on_contended_host() {
        return READ_TIMEOUT_CONTENDED;
    }
    READ_TIMEOUT_LOCAL
}

/// How much of the server's stderr a timeout report quotes.
const STDERR_TAIL_LINES: usize = 20;

/// How long a report waits for the stderr drain to reach the end.
///
/// A crashed server's last line can still be in flight when stdout reaches EOF,
/// and that line is the point of the report. Short, because a live server's
/// stderr never ends: this is paid on a failure that already waited 30 seconds.
const STDERR_SETTLE: Duration = Duration::from_millis(500);

struct McpClient {
    child: Child,
    /// `Option` so a test can close the write end (`close_request_pipe`) to send
    /// the server a stdin EOF and then watch it exit, the way a disconnecting
    /// client does. `None` once closed; every other test keeps it `Some`.
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    /// Drained on a thread so the server never blocks on a full pipe, and kept
    /// so a failure can quote it. Discarding stderr made a server that died
    /// look exactly like one that was merely slow.
    ///
    /// Bounded to the tail the report actually prints. A server stuck in an
    /// error loop writes for the whole 120 s wait, and keeping every line would
    /// exhaust the runner before the report that explains it was ever produced.
    stderr: Arc<Mutex<VecDeque<String>>>,
    /// Disconnects when the drain thread reaches EOF, which is the report's
    /// signal that stderr is complete. Without waiting for it, stdout can
    /// disconnect first and a crash reads as "wrote nothing".
    ///
    /// A channel rather than a `JoinHandle`, because the wait has to be
    /// bounded and `join` has no timeout. The stderr of a server that closed
    /// stdout and kept running never reaches EOF at all, and a diagnostic that
    /// blocks forever is the failure this report exists to end.
    stderr_done: mpsc::Receiver<()>,
    /// Per client, not read from the environment at each request: a test that
    /// shortened a global would race every other test in this binary.
    timeout: Duration,
    next_id: i64,
}

impl McpClient {
    /// The default harness runs with the semantic tier **off**. That is also
    /// the product default now, so this is belt and braces: it keeps a future
    /// default flip from quietly turning the suite into a network-dependent,
    /// rate-limitable thing that kicks off an ~86 MB model download on every
    /// `cargo test`. Tests that exercise the tier opt in with
    /// [`spawn_with_semantic`].
    fn spawn(root: &Path) -> McpClient {
        McpClient::launch(root, &["--no-semantic"])
    }

    /// For the semantic tests. Opts in explicitly, so the flag alone proves the
    /// enable path rather than leaning on a `[semantic]` config file.
    fn spawn_with_semantic(root: &Path) -> McpClient {
        McpClient::launch(root, &["--semantic"])
    }

    fn launch(root: &Path, extra: &[&str]) -> McpClient {
        Self::launch_from(root, extra, true)
    }

    fn launch_from(root: &Path, extra: &[&str], explicit_root: bool) -> McpClient {
        let mut command = Command::new(env!("CARGO_BIN_EXE_scout"));
        if explicit_root {
            command.arg("--root").arg(root);
        } else {
            command.current_dir(root);
        }
        let mut child = command
            .arg("--no-telemetry")
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("scout binary spawns");
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout: ChildStdout = child.stdout.take().expect("stdout piped");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        // Drained rather than left to fill: a piped stderr nobody reads blocks
        // the server once the pipe is full, which would invent the very hang
        // these reports exist to explain.
        let stderr_log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        // `done_tx` is never sent on: the report waits for it to *disconnect*,
        // which happens when the thread ends. If stderr was not piped at all
        // the sender drops here, so the wait is already satisfied.
        let (done_tx, stderr_done) = mpsc::channel::<()>();
        if let Some(stderr) = child.stderr.take() {
            let sink = Arc::clone(&stderr_log);
            std::thread::spawn(move || {
                let _done = done_tx;
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let mut held = sink.lock().unwrap_or_else(|e| e.into_inner());
                    held.push_back(line);
                    while held.len() > STDERR_TAIL_LINES {
                        held.pop_front();
                    }
                }
            });
        }
        let mut client = McpClient {
            child,
            stdin: Some(stdin),
            lines,
            stderr: stderr_log,
            stderr_done,
            timeout: read_timeout(),
            next_id: 0,
        };
        client.initialize();
        client
    }

    /// Writes fail through the same report as a timeout does.
    ///
    /// A server that exits before the request is written breaks here, not at
    /// `recv_timeout` — the pipe is gone, so `write_all` returns an error. That
    /// is the ordinary shape of a startup failure, and it used to end at
    /// `.expect("write request")`: a bare panic, with the stderr that explains
    /// it collected and never printed.
    fn send(&mut self, value: Value) {
        let mut line = value.to_string();
        line.push('\n');
        let pipe = self
            .stdin
            .as_mut()
            .expect("the request pipe is open for a send");
        if let Err(e) = pipe.write_all(line.as_bytes()).and_then(|()| pipe.flush()) {
            panic!(
                "the test failed to send to the server ({e}).\n{}",
                self.diagnostics()
            );
        }
    }

    /// Why the server is not answering, and what to do about it.
    ///
    /// The two causes look identical from the outside and have opposite
    /// remedies: the server died, or the host is too loaded to answer yet.
    /// Separating them is the whole point, because reading a job log to tell
    /// them apart cost three diagnoses in two days.
    ///
    /// Shared by every failure path, not just the timeout. A server that exits
    /// before a request is written fails in `send` instead, and that is a common
    /// startup failure — it must not fall back to a bare panic.
    fn diagnostics(&mut self) -> String {
        // Let the drain settle before quoting it. Stdout can reach EOF before
        // the last stderr line arrives, and unconditionally is simpler than a
        // rule about when it can: the cost is half a second on a report that
        // already waited thirty.
        let _ = self.stderr_done.recv_timeout(STDERR_SETTLE);

        let exited = match self.child.try_wait() {
            Ok(Some(status)) => Some(format!("the server already exited ({status})")),
            Ok(None) => None,
            Err(e) => Some(format!("the report cannot read the server's state ({e})")),
        };

        let advice = match &exited {
            Some(_) => "That is not contention. The server failed to start, or it crashed. \
                        A re-run will not help. Read its stderr below."
                .to_string(),
            // Only the self-hosted host is the contended one, so a developer
            // machine and a hosted runner get neutral wording rather than blame
            // aimed at a machine they do not run on.
            None if on_contended_host() => format!(
                "This host carries twelve runner services across three repositories, \
                 so a busy host is a likelier cause than a hang. Re-run before you \
                 believe it. Raise {TIMEOUT_ENV} if it recurs."
            ),
            None => format!(
                "The server is alive but slow. Look for a genuine hang first. \
                 Raise {TIMEOUT_ENV} if the host is merely busy."
            ),
        };

        let held = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let tail = if held.is_empty() {
            "  (the server wrote nothing to stderr)".to_string()
        } else {
            held.iter()
                .rev()
                .take(STDERR_TAIL_LINES)
                .rev()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let state = exited.unwrap_or_else(|| {
            "the server still runs, so it is too slow rather than dead".to_string()
        });
        format!("{state}.\n{advice}\nserver stderr (last {STDERR_TAIL_LINES} lines):\n{tail}")
    }

    fn timeout_report(&mut self, method: &str, id: i64, waited: Duration) -> String {
        format!(
            "no response to {method} (id {id}) after {waited:?}.\n{}",
            self.diagnostics()
        )
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let started = std::time::Instant::now();
        let deadline = started + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let line = match self.lines.recv_timeout(remaining) {
                Ok(line) => line,
                Err(_) => panic!("{}", self.timeout_report(method, id, started.elapsed())),
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(v.get("error").is_none(), "JSON-RPC error: {v}");
                return v["result"].clone();
            }
        }
    }

    fn initialize(&mut self) {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "scout-e2e", "version": "0.0.0" }
            }),
        );
        assert_eq!(result["serverInfo"]["name"], "scout");
        // Pinned alongside `server_status.version`, which reports the same
        // constant. Both are how a caller tells which build is answering, and
        // two fields that disagree would be worse than one.
        assert_eq!(
            result["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION"),
            "the handshake reports the build's own version"
        );
        let instructions = result["instructions"]
            .as_str()
            .expect("instructions present");
        // scout describes scout. It used to carry a routing rule naming the
        // compiler-grade servers and a carve-out for the one of them without a
        // text-search tool; both are gone, and their absence is pinned so the
        // guidance cannot drift back in unnoticed.
        //
        // Matched on the product name and on the routing phrases, not on the
        // substring "glider": the instructions legitimately name
        // `.glider/scout/config.toml` and `~/.glidermcp/`, which are scout's own
        // paths and say nothing about another server.
        for banned in [
            "tglider",
            "prefer it for its language",
            "compiler-grade",
            "glider's own search_text",
            "find_references",
        ] {
            assert!(
                !instructions.contains(banned),
                "instructions still carry sibling guidance ({banned}): {instructions}"
            );
        }
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    }

    /// Call a tool and parse scout's response envelope from the text content.
    fn tool(&mut self, name: &str, mut arguments: Value) -> Value {
        // Existing tests exercise the original full contract explicitly.
        arguments
            .as_object_mut()
            .unwrap()
            .entry("responseDetail")
            .or_insert(json!("full"));
        self.tool_default(name, arguments)
    }

    fn tool_default(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let text = result["content"][0]["text"].as_str().expect("text content");
        serde_json::from_str(text).expect("envelope is JSON")
    }

    /// Close the request pipe so the server's stdin reaches EOF — the disconnect
    /// signal a well-behaved MCP client sends. Dropping the write end is the
    /// whole action; idempotent, since a second call finds it already gone.
    fn close_request_pipe(&mut self) {
        self.stdin.take();
    }

    /// Wait up to `bound` for the server to exit on its own, without killing it.
    /// Returns the exit status if it exited in time, or `None` if it was still
    /// running at the deadline — the shape of the process leak this guards
    /// against. Polls rather than blocking, so the wait is bounded even when the
    /// server never exits (a bare `wait()` would hang the run it exists to fail).
    fn wait_for_exit(&mut self, bound: Duration) -> Option<std::process::ExitStatus> {
        let deadline = std::time::Instant::now() + bound;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {}
                Err(_) => return None,
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A small polyglot fixture workspace.
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let write = |rel: &str, content: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    };
    write(".gitignore", "target/\n*.log\n");
    write(
        "rust/src/main.rs",
        "fn main() {\n    let needle = 42; // needle here\n    handle_request();\n}\n",
    );
    write(
        "ts/src/app.ts",
        "export function handleRequest(req: Request) {\n  // needle in typescript\n  return req;\n}\n",
    );
    write(
        "cs/Program.cs",
        "class Program { static void Main() { /* needle */ } }\n",
    );
    write("py/tool.py", "def handle_request():\n    return 'needle'\n");
    write(
        "go/widget.go",
        "package main\ntype Widget struct { size int }\nfunc (w *Widget) Resize() {}\n",
    );
    write(
        "docs/notes.md",
        "# Notes\n\nThe needle in the haystack. id=42 id=7\n",
    );
    write("target/out.txt", "needle in ignored dir\n");
    write("app.log", "needle in ignored file\n");
    // Hidden but non-gitignored: indexed by default (W1). Carries the common
    // needle (so it participates in rg --hidden parity) plus a unique token.
    write(
        ".github/workflows/ci.yml",
        "on: push\n# needle in the ci workflow: cihidden_marker\n",
    );
    // >1MB file exercising the large-file path (needle near the end).
    let mut big = String::with_capacity(1_300_000);
    for i in 0..40_000 {
        big.push_str(&format!("filler line {i}\n"));
    }
    big.push_str("the big needle\n");
    write("generated/big_file.rs", &big);
    // Binary blob: matches inside must not surface.
    std::fs::write(root.join("assets_blob.bin"), b"needle\x00needle").unwrap();
    dir
}

/// The review primitive end to end: a body edit resolves to its function
/// (`unknown`, scout is structural), a pure addition to `added`, and an
/// unsupported-language file is reported, not dropped (FR4).
#[test]
fn changed_symbols_resolves_a_diff_to_declarations() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let before = "fn f() {\n    let x = 1;\n}\n";
    let after = "fn f() {\n    let x = 2;\n}\nfn g() {}\n";
    let env = client.tool(
        "changed_symbols",
        json!({
            "hunks": [
                // f's body changed (both sides) → unknown.
                { "beforePath": "src/lib.rs", "beforeText": before, "beforeRange": { "startLine": 2, "endLine": 2 },
                  "afterPath": "src/lib.rs", "afterText": after, "afterRange": { "startLine": 2, "endLine": 2 } },
                // g is new (after side only) → added.
                { "afterPath": "src/lib.rs", "afterText": after, "afterRange": { "startLine": 4, "endLine": 4 } },
                // A file no grammar covers → reported unsupported, never dropped.
                { "afterPath": "notes.txt", "afterText": "hello\n", "afterRange": { "startLine": 1, "endLine": 1 } }
            ]
        }),
    );
    assert_eq!(env["success"], true, "{env}");
    let syms = env["data"]["symbols"].as_array().unwrap();
    let by = |name: &str| syms.iter().find(|s| s["name"] == name).unwrap();
    assert_eq!(by("f")["classification"], "unknown", "{env}");
    assert_eq!(by("f")["kind"], "function");
    assert_eq!(by("f")["stableKey"], false, "scout has no stable key");
    assert_eq!(by("g")["classification"], "added");
    assert_eq!(
        env["data"]["coverage"]["unsupportedLanguageFiles"],
        json!(["notes.txt"]),
        "an unsupported file is named, not dropped: {env}"
    );
    assert_eq!(env["data"]["summary"]["total"], 2);
    // A malformed range is refused, not clamped.
    let bad = client.tool(
        "changed_symbols",
        json!({ "hunks": [ { "afterPath": "a.rs", "afterText": "fn a(){}\n", "afterRange": { "startLine": 0, "endLine": 1 } } ] }),
    );
    assert_eq!(bad["success"], false, "1-based ranges start at 1: {bad}");
}

#[test]
fn cli_limits_apply_to_real_searches_after_reload() {
    let fx = fixture();
    let mut client = McpClient::launch(
        fx.path(),
        &[
            "--find-budget",
            "0",
            "--take-max",
            "1",
            "--parse-cap",
            "1",
            "--load",
            "low",
        ],
    );
    for reload in [false, true] {
        if reload {
            client.tool("unload", json!({}));
            client.tool("load", json!({"root": fx.path()}));
        }
        for mode in ["literal", "regex", "word", "fuzzy"] {
            let result = client.tool(
                "find",
                json!({"query":"needle", "target":"content", "match":mode, "take":100}),
            );
            let matches = result["data"]["matches"]
                .as_array()
                .unwrap_or_else(|| panic!("{result}"));
            assert_eq!(matches.len(), 1, "{mode}: {result}");
        }
        let result = client.tool(
            "find",
            json!({"query":"handle", "target":"symbols", "take":100}),
        );
        assert_eq!(result["meta"]["partial"], true, "{result}");
    }
}

#[test]
fn cli_page_cap_applies_to_inline_tools_while_unloaded() {
    let fx = fixture();
    let mut client = McpClient::launch(fx.path(), &["--take-max", "1"]);
    for unloaded in [false, true] {
        if unloaded {
            client.tool("unload", json!({}));
        }
        let result = client.tool("changed_symbols", json!({
            "take": 100,
            "hunks": [{"afterPath":"a.rs", "afterText":"fn a() {}\nfn b() {}\n", "afterRange":{"startLine":1,"endLine":2}}]
        }));
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(
            result["data"]["symbols"].as_array().unwrap().len(),
            1,
            "{result}"
        );
    }
}

#[test]
fn tools_list_matches_contract() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let result = client.request("tools/list", json!({}));
    let tools = result["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 7);
    let by_name = |n: &str| {
        tools
            .iter()
            .find(|t| t["name"] == n)
            .unwrap_or_else(|| panic!("tool {n}"))
    };

    let find = by_name("find");
    assert_eq!(find["annotations"]["readOnlyHint"], true);
    assert_eq!(find["annotations"]["openWorldHint"], false);
    let props = &find["inputSchema"]["properties"];
    for field in [
        "query",
        "target",
        "match",
        "case",
        "scope",
        "skip",
        "take",
        "maxPreviewChars",
        "pathStyle",
    ] {
        assert!(props.get(field).is_some(), "find schema field {field}");
    }

    let sync = by_name("sync");
    assert_eq!(
        sync["annotations"]["readOnlyHint"], false,
        "sync is a deliberate write (invariant 11)"
    );
    assert_eq!(sync["annotations"]["destructiveHint"], false);
    assert_eq!(sync["annotations"]["openWorldHint"], false);

    let status = by_name("server_status");
    assert_eq!(status["annotations"]["readOnlyHint"], true);

    // Workspace lifecycle: repoint and free the resident index at runtime.
    let load = by_name("load");
    assert_eq!(
        load["annotations"]["readOnlyHint"], false,
        "load repoints the workspace"
    );
    assert_eq!(load["annotations"]["destructiveHint"], false);
    assert_eq!(
        load["annotations"]["openWorldHint"], true,
        "load{{semantic:true}} can trigger the one-time model download"
    );
    assert!(load["inputSchema"]["required"].is_null());
    assert_eq!(load["inputSchema"]["oneOf"].as_array().unwrap().len(), 2);
    assert!(load["inputSchema"]["properties"].get("roots").is_some());
    assert!(load["inputSchema"]["properties"].get("root").is_some());
    assert!(
        load["inputSchema"]["properties"]
            .get("acknowledge")
            .is_some()
    );
    assert!(
        load["inputSchema"]["properties"].get("semantic").is_some(),
        "load advertises the semantic flag"
    );

    let unload = by_name("unload");
    assert_eq!(unload["annotations"]["readOnlyHint"], false);
    assert_eq!(unload["annotations"]["destructiveHint"], false);
    assert_eq!(unload["annotations"]["openWorldHint"], false);

    // The review primitive (diff → declarations): read-only, local, no network.
    let changed = by_name("changed_symbols");
    assert_eq!(changed["annotations"]["readOnlyHint"], true);
    assert_eq!(changed["annotations"]["openWorldHint"], false);
    assert_eq!(changed["inputSchema"]["required"], json!(["hunks"]));
    assert!(
        changed["inputSchema"]["properties"].get("hunks").is_some(),
        "changed_symbols advertises hunks"
    );

    // The one tool that reaches an external service, and the one exception to invariant 11.
    let feedback = by_name("send_feedback");
    assert_eq!(
        feedback["annotations"]["openWorldHint"], true,
        "send_feedback publishes to an external service"
    );
    assert_eq!(feedback["annotations"]["readOnlyHint"], false);
    assert_eq!(feedback["annotations"]["destructiveHint"], false);
    assert_eq!(
        feedback["inputSchema"]["required"],
        json!(["category", "message"])
    );
    let feedback_props = &feedback["inputSchema"]["properties"];
    for field in [
        "category",
        "message",
        "relatedTool",
        "harness",
        "model",
        "otherMcpServers",
    ] {
        assert!(
            feedback_props.get(field).is_some(),
            "send_feedback schema field {field}"
        );
    }
}

/// The worktree fix: one long-lived server, started on root A, repoints
/// at root B via `load` and answers B's content; `unload` frees the index and
/// index-scoped tools then refuse with a pointer to `load`. Every step's
/// `meta.generation` moves so a caller can detect the repoint.
#[test]
fn load_repoints_the_index_and_unload_frees_it() {
    let a = fixture();
    let mut client = McpClient::spawn(a.path());

    let generation_before = client.tool("server_status", json!({}))["meta"]["generation"]
        .as_u64()
        .expect("generation in meta");

    // A second workspace carrying a marker that is not in A.
    let b = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(b.path().join("src")).unwrap();
    std::fs::write(
        b.path().join("src/only_in_b.rs"),
        "pub fn f() { let unique_b_marker = 1; }\n",
    )
    .unwrap();

    // B is a separate temp dir, outside A's family, so the repoint must be
    // acknowledged (the sandbox-widening guard).
    let refused = client.tool("load", json!({ "root": b.path().to_string_lossy() }));
    assert_eq!(
        refused["success"], false,
        "out-of-family load is gated: {refused}"
    );
    assert!(
        refused["error"]
            .as_str()
            .unwrap_or_default()
            .contains("acknowledge"),
        "the gate names its opt-in: {refused}"
    );

    let loaded = client.tool(
        "load",
        json!({ "root": b.path().to_string_lossy(), "acknowledge": true }),
    );
    assert_eq!(
        loaded["success"], true,
        "acknowledged load succeeds: {loaded}"
    );
    assert!(
        loaded["meta"]["generation"].as_u64().unwrap() > generation_before,
        "load bumps the generation: {loaded}"
    );

    let found = client.tool(
        "find",
        json!({ "query": "unique_b_marker", "match": "literal", "target": "content" }),
    );
    assert_eq!(found["success"], true, "find after repoint: {found}");
    assert!(
        found["data"]["matches"].as_array().map_or(0, |m| m.len()) >= 1,
        "B's marker is found once the index points at B: {found}"
    );

    let unloaded = client.tool("unload", json!({}));
    assert_eq!(unloaded["success"], true, "unload: {unloaded}");
    assert_eq!(unloaded["data"]["loaded"], false);

    let status = client.tool("server_status", json!({}));
    assert_eq!(
        status["data"]["loaded"], false,
        "status reports unloaded: {status}"
    );
    // Process-scoped state survives the unload: the feedback block the server
    // instructions point callers at is still reported (feedback stays callable),
    // even though the index-scoped blocks are gone.
    assert!(
        status["data"]["feedback"].is_object(),
        "unloaded status still reports the process-scoped feedback block: {status}"
    );
    assert!(
        status["data"]["indexedFiles"].is_null(),
        "but the index-scoped blocks are absent while unloaded: {status}"
    );

    let after = client.tool("find", json!({ "query": "x", "match": "literal" }));
    assert_eq!(after["success"], false, "find refuses when unloaded");
    assert!(
        after["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no workspace"),
        "the refusal points at load: {after}"
    );
}

/// The family gate resolves `..` and symlinks before it decides: a path that is a
/// *string* descendant of the home root but resolves outside it (here the home
/// root's own parent, reached via `..`) is refused without the acknowledgement,
/// rather than silently indexed outside the sandbox. This is the security
/// regression for the canonicalize-before-check fix — a raw prefix check accepts
/// `<home>/..` because its string still begins with the home path.
#[test]
fn a_traversal_path_out_of_the_family_is_gated() {
    let a = fixture();
    let mut client = McpClient::spawn(a.path());

    let escape = a.path().join("..");
    let refused = client.tool("load", json!({ "root": escape.to_string_lossy() }));
    assert_eq!(
        refused["success"], false,
        "a `..` escape out of the family is gated: {refused}"
    );
    assert!(
        refused["error"]
            .as_str()
            .unwrap_or_default()
            .contains("acknowledge"),
        "the gate names its opt-in: {refused}"
    );

    // A relative root is refused before it touches the disk: it would resolve
    // against the server's cwd, not the client's workspace.
    let relative = client.tool("load", json!({ "root": "some/relative/dir" }));
    assert_eq!(
        relative["success"], false,
        "relative root refused: {relative}"
    );
    assert!(
        relative["error"]
            .as_str()
            .unwrap_or_default()
            .contains("absolute"),
        "the refusal names the requirement: {relative}"
    );
}

/// A `--no-semantic` server carries a process override of `Some(false)`, and an
/// absent `semantic` on the load falls back to it — so it beats the loaded root's
/// own config-on, and the tier stays "turned off" with no warmer started. (The
/// tri-state resolution: `requested.or(process_default)`.)
#[test]
fn a_no_semantic_server_overrides_the_loaded_roots_semantic_config() {
    let a = fixture();
    let mut client = McpClient::spawn(a.path()); // spawn passes --no-semantic

    let b = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(b.path().join("src")).unwrap();
    std::fs::write(b.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    // A config that would turn the semantic tier on — but the server's
    // --no-semantic overrides it for a load that names no `semantic` of its own.
    std::fs::create_dir_all(b.path().join(".glider/scout")).unwrap();
    std::fs::write(
        b.path().join(".glider/scout/config.toml"),
        "[semantic]\nenabled = true\n",
    )
    .unwrap();

    let loaded = client.tool(
        "load",
        json!({ "root": b.path().to_string_lossy(), "acknowledge": true }),
    );
    assert_eq!(loaded["success"], true, "load succeeds: {loaded}");
    let semantic = &loaded["data"]["tiers"]["semantic"];
    assert_eq!(
        semantic["available"], false,
        "the --no-semantic override keeps it off: {loaded}"
    );
    assert!(
        semantic["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("turned off"),
        "off because --no-semantic overrides the root config, no warmer: {loaded}"
    );
}

/// The tri-state `semantic` flag on `load`, exercised without any model download:
/// a root config naming a model scout cannot provision (no manifest) makes an
/// *enabled* tier fail fast at provisioning, so it is observably on (not "turned
/// off") yet never reaches the network. Covers all three resolutions.
#[test]
fn the_load_semantic_flag_is_tri_state() {
    // A worktree whose config would enable semantic but names an unprovisionable
    // model, so enabling the tier here never downloads anything.
    let make_root = |enabled: bool| {
        let d = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        std::fs::create_dir_all(d.path().join(".glider/scout")).unwrap();
        std::fs::write(
            d.path().join(".glider/scout/config.toml"),
            format!("[semantic]\nenabled = {enabled}\nmodel = \"no-such-test-model\"\n"),
        )
        .unwrap();
        d
    };
    let is_off = |v: &serde_json::Value| {
        v["data"]["tiers"]["semantic"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("turned off")
    };

    // (1) No process flag → the loaded root's config governs (config on → on).
    let a = make_root(false);
    let mut plain = McpClient::launch(a.path(), &[]); // no --semantic / --no-semantic
    let on_by_config = make_root(true);
    let r = plain.tool(
        "load",
        json!({ "root": on_by_config.path().to_string_lossy(), "acknowledge": true }),
    );
    assert_eq!(r["success"], true, "{r}");
    assert!(!is_off(&r), "no flag → root config enables the tier: {r}");
    drop(plain);

    // (2) Explicit semantic:false overrides a --semantic server.
    let c = make_root(false);
    let mut semantic_server = McpClient::spawn_with_semantic(c.path());
    let off_by_config = make_root(false);
    let r = semantic_server.tool(
        "load",
        json!({ "root": off_by_config.path().to_string_lossy(), "acknowledge": true, "semantic": false }),
    );
    assert_eq!(r["success"], true, "{r}");
    assert!(
        is_off(&r),
        "semantic:false beats the --semantic default: {r}"
    );
    drop(semantic_server);

    // (3) Explicit semantic:true overrides a --no-semantic server.
    let e = make_root(false);
    let mut no_semantic_server = McpClient::spawn(e.path());
    let on_by_override = make_root(false);
    let r = no_semantic_server.tool(
        "load",
        json!({ "root": on_by_override.path().to_string_lossy(), "acknowledge": true, "semantic": true }),
    );
    assert_eq!(r["success"], true, "{r}");
    assert!(
        !is_off(&r),
        "semantic:true beats the --no-semantic default: {r}"
    );

    // A non-boolean semantic is a clear refusal, not silently ignored.
    let bad = no_semantic_server.tool(
        "load",
        json!({ "root": e.path().to_string_lossy(), "semantic": "yes" }),
    );
    assert_eq!(bad["success"], false, "{bad}");
    assert!(
        bad["error"]
            .as_str()
            .unwrap_or_default()
            .contains("boolean"),
        "{bad}"
    );
}

/// The inline semantic signal: a `find` that asked for the tier carries a
/// structured `meta.semantic { state, ... }`, so an agent decides from the answer
/// whether to wait; a `find` that never touched the tier carries none. The exact
/// `building` percent/eta numbers are unit-tested (a stable warming state needs a
/// real model); here the model is unprovisionable, so the tier is building/degraded
/// and the query still answers lexically.
#[test]
fn a_semantic_find_carries_the_inline_tier_state() {
    let d = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(d.path().join("src")).unwrap();
    std::fs::write(d.path().join("src/lib.rs"), "pub fn needle() {}\n").unwrap();
    std::fs::create_dir_all(d.path().join(".glider/scout")).unwrap();
    std::fs::write(
        d.path().join(".glider/scout/config.toml"),
        "[semantic]\nenabled = true\nmodel = \"no-such-test-model\"\n",
    )
    .unwrap();

    let start = fixture();
    let mut client = McpClient::launch(start.path(), &[]);
    let loaded = client.tool(
        "load",
        json!({ "root": d.path().to_string_lossy(), "acknowledge": true, "semantic": true }),
    );
    assert_eq!(loaded["success"], true, "semantic load: {loaded}");

    // A semantic query: the tier is not ready (unprovisionable), so it answers
    // lexically AND reports the tier state inline.
    let sem = client.tool("find", json!({ "query": "needle", "target": "semantic" }));
    assert_eq!(sem["success"], true, "answered lexically: {sem}");
    assert_eq!(sem["data"]["route"]["tier"], "lexical", "degraded: {sem}");
    let state = sem["meta"]["semantic"]["state"]
        .as_str()
        .unwrap_or_default();
    assert!(
        state == "building" || state == "degraded",
        "a requested-semantic find carries the inline state: {sem}"
    );
    assert!(
        sem["meta"]["degraded"]
            .as_str()
            .unwrap_or_default()
            .contains("semantic tier unavailable"),
        "the human degrade string is unchanged: {sem}"
    );

    // A plain literal search never touched the tier, so it carries no semantic
    // block — the attach-scope pin.
    let lex = client.tool("find", json!({ "query": "needle", "match": "literal" }));
    assert_eq!(lex["success"], true, "{lex}");
    assert!(
        lex["meta"]["semantic"].is_null(),
        "a non-semantic find stays clean: {lex}"
    );

    // server_status mirrors the same structured state additively, keeping the
    // existing available/reason fields.
    let status = client.tool("server_status", json!({}));
    let sem_tier = &status["data"]["tiers"]["semantic"];
    assert!(
        sem_tier["state"].is_string(),
        "server_status carries the structured state: {status}"
    );
    assert!(
        sem_tier.get("available").is_some(),
        "the existing available field is intact: {status}"
    );
}

/// A same-root reload of a semantic build quiesces the outgoing warmer before
/// building the replacement, then proceeds. The warmer here fails provisioning
/// fast (unprovisionable model), so it stops promptly and the reload is not
/// refused — the happy path of the quiesce gate.
#[test]
fn a_same_root_semantic_reload_quiesces_and_proceeds() {
    let a = fixture();
    let mut client = McpClient::launch(a.path(), &[]);

    let b = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(b.path().join("src")).unwrap();
    std::fs::write(b.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    std::fs::create_dir_all(b.path().join(".glider/scout")).unwrap();
    std::fs::write(
        b.path().join(".glider/scout/config.toml"),
        "[semantic]\nenabled = true\nmodel = \"no-such-test-model\"\n",
    )
    .unwrap();
    let root = json!({ "root": b.path().to_string_lossy(), "acknowledge": true, "semantic": true });

    let first = client.tool("load", root.clone());
    assert_eq!(first["success"], true, "first semantic load: {first}");
    let gen1 = first["meta"]["generation"].as_u64().unwrap();

    // Reload the SAME root: the outgoing warmer must quiesce before the new build.
    let second = client.tool("load", root);
    assert_eq!(
        second["success"], true,
        "same-root reload proceeds after quiescing the old warmer: {second}"
    );
    assert!(
        second["meta"]["generation"].as_u64().unwrap() > gen1,
        "the reload installed a new generation: {second}"
    );
}

/// A→B→A end-to-end: loading away from a semantic root and back completes and
/// installs a fresh build, rather than deadlocking or refusing. The warmers exit
/// promptly here (unprovisionable model), so the swap-time retire quiesces within
/// its window and drops each state — the park→take registry branch is not hit, and
/// a writer that must actually be waited on is covered by the quiesce primitive
/// tests. This pins that the load path stays correct across the whole A→B→A cycle.
#[test]
fn reloading_a_previously_retired_semantic_root_proceeds() {
    let start = fixture();
    let mut client = McpClient::launch(start.path(), &[]);

    let semantic_root = |name: &str| {
        let d = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("src/lib.rs"),
            format!("pub fn {name}() {{}}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(d.path().join(".glider/scout")).unwrap();
        std::fs::write(
            d.path().join(".glider/scout/config.toml"),
            "[semantic]\nenabled = true\nmodel = \"no-such-test-model\"\n",
        )
        .unwrap();
        d
    };
    let a = semantic_root("a");
    let b = semantic_root("b");
    let load = |root: &tempfile::TempDir| json!({ "root": root.path().to_string_lossy(), "acknowledge": true, "semantic": true });

    let first = client.tool("load", load(&a));
    assert_eq!(first["success"], true, "load A: {first}");

    // Load B: A's state is swapped away and retired (keyed by A's vectors dir).
    let away = client.tool("load", load(&b));
    assert_eq!(away["success"], true, "load B retires A: {away}");

    // Back to A: the retired A must quiesce before this new A build opens the store.
    let back = client.tool("load", load(&a));
    assert_eq!(
        back["success"], true,
        "A→B→A proceeds after quiescing the retired A state: {back}"
    );
}

/// Feedback lives at workspace scope, so it still answers after `unload`: a caller
/// can report a failure (a `load` that just failed, say) when nothing is indexed.
/// It is disabled in a dev build, but it answers for its own arguments rather than
/// giving the index-scoped "no workspace is loaded" refusal.
#[test]
fn send_feedback_answers_while_unloaded() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let unloaded = client.tool("unload", json!({}));
    assert_eq!(unloaded["data"]["loaded"], false, "{unloaded}");

    let env = client.tool(
        "send_feedback",
        json!({ "category": "praise", "message": "reported with nothing loaded" }),
    );
    assert!(
        !env["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no workspace"),
        "feedback is not index-scoped: {env}"
    );
    assert_eq!(
        env["data"]["feedback"]["enabled"], false,
        "it reached the feedback path (disabled in a dev build): {env}"
    );

    let missing = client.tool("send_feedback", json!({ "message": "probe" }));
    assert_eq!(
        missing["error"], "'category' is required",
        "a bad argument is still named while unloaded: {missing}"
    );
}

/// A dev build bakes no `SCOUT_FEEDBACK_ENDPOINT`, so the tool is registered and disabled. That
/// is the shape every CI and alpha build has, and the one an operator sees when asking why a
/// report went nowhere.
#[test]
fn send_feedback_is_registered_and_disabled_in_a_dev_build() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "send_feedback",
        json!({ "category": "praise", "message": "end-to-end probe, not a real report" }),
    );
    assert_eq!(env["success"], false, "{env}");
    assert_eq!(env["data"]["feedback"]["enabled"], false);
    assert_eq!(env["data"]["feedback"]["reason"], "no_endpoint");
    assert!(
        env["error"]
            .as_str()
            .unwrap()
            .contains("send_feedback is disabled"),
        "{env}"
    );
}

/// A disabled tool still answers for its own arguments: a caller that omitted `category` is told
/// that, not merely that the tool is off.
#[test]
fn send_feedback_names_a_bad_argument_even_when_disabled() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());

    let missing = client.tool("send_feedback", json!({ "message": "probe" }));
    assert_eq!(missing["success"], false);
    assert_eq!(missing["error"], "'category' is required");

    let unknown = client.tool(
        "send_feedback",
        json!({ "category": "complaint", "message": "probe" }),
    );
    assert_eq!(unknown["success"], false);
    let error = unknown["error"].as_str().unwrap();
    assert!(error.contains("'category' must be one of"), "{error}");
    assert!(error.contains("got 'complaint'"), "{error}");
}

#[test]
fn server_status_reports_the_feedback_block() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool("server_status", json!({}));
    assert_eq!(env["success"], true, "{env}");
    let feedback = &env["data"]["feedback"];
    assert_eq!(feedback["enabled"], false);
    assert_eq!(feedback["reason"], "no_endpoint");
    assert_eq!(feedback["maxPerSession"], 5);
    assert_eq!(
        feedback["remainingThisSession"], 0,
        "a tool that cannot send has no allowance to advertise"
    );
    assert!(
        feedback["detail"].as_str().unwrap().contains("frozen"),
        "{feedback}"
    );
}

#[test]
fn strict_find_round_trip_and_route_echo() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "match": "literal" }),
    );
    assert_eq!(env["success"], true, "{env}");
    let data = &env["data"];
    assert_eq!(
        data["route"],
        json!({ "target": "content", "match": "literal", "tier": "lexical" })
    );
    assert_eq!(data["exhaustive"], true);
    assert_eq!(
        data["coverage"]["complete"], true,
        "an exhaustive answer reports full coverage of its scope"
    );
    assert!(data["coverage"]["stoppedAt"].is_null());
    assert!(env["meta"]["degraded"].is_null());
    // Issue #469: the searched root rides on every answer, not only empty ones,
    // so a caller never has to infer which tree produced a result.
    let root = data["scope"]["root"]
        .as_str()
        .unwrap_or_else(|| panic!("scope.root missing: {data}"));
    assert!(
        !root.is_empty() && !root.contains('\\'),
        "the root is reported with forward slashes, like server_status: {root}"
    );

    let matches = data["matches"].as_array().unwrap();
    let paths: Vec<&str> = matches
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"rust/src/main.rs"),
        "forward-slash relative paths: {paths:?}"
    );
    assert!(
        paths.contains(&"generated/big_file.rs"),
        "large file matched from disk"
    );
    assert!(
        !paths.iter().any(|p| p.starts_with("target/")),
        "gitignored dir excluded"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with(".log")),
        "gitignored glob excluded"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with(".bin")),
        "binary blob skipped"
    );

    let first = &matches[0];
    assert!(first["line"].as_u64().unwrap() >= 1);
    assert!(first["column"].as_u64().unwrap() >= 1);
    assert!(first["preview"].as_str().unwrap().contains("needle"));
    assert!(!first["matchSpans"].as_array().unwrap().is_empty());

    // Determinism: sorted by path, then position.
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted, "path-then-position order");
}

#[test]
fn empty_strict_result_is_success_true_with_fuzzy_hint() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({ "query": "zzz_does_not_exist", "target": "content" }),
    );
    assert_eq!(
        env["success"], true,
        "invariant 2: zero matches is a valid result"
    );
    assert_eq!(env["data"]["matches"], json!([]));
    assert_eq!(env["data"]["exhaustive"], true);
    let hints = env["data"]["hints"].as_array().unwrap();
    assert!(
        hints.iter().any(|h| h.as_str().unwrap().contains("fuzzy")),
        "zero-hit strict suggests (never auto-runs) a fuzzy retry: {hints:?}"
    );

    // Issue #469: a clean empty result over the wrong root is indistinguishable
    // from code that does not exist, so the hint names the tree it searched and
    // how much of it there was.
    let root = env["data"]["scope"]["root"].as_str().unwrap().to_string();
    let in_scope = env["data"]["coverage"]["inScopeFiles"].as_u64().unwrap();
    assert!(
        hints.iter().any(|h| {
            let h = h.as_str().unwrap();
            h.contains(&root) && h.contains(&in_scope.to_string())
        }),
        "a zero-hit hint names the searched root and the in-scope count \
         (root {root}, {in_scope} files): {hints:?}"
    );
}

#[test]
fn regex_and_word_modes() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool("find", json!({ "query": "/id=\\d+/", "target": "content" }));
    assert_eq!(
        env["data"]["route"]["match"], "regex",
        "/re/ marker forces regex"
    );
    assert_eq!(env["data"]["paging"]["total"], 2);

    let env = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "match": "word" }),
    );
    assert_eq!(env["data"]["route"]["match"], "word");
    assert_eq!(env["data"]["exhaustive"], true);

    let bad = client.tool(
        "find",
        json!({ "query": "(unclosed", "target": "content", "match": "regex" }),
    );
    assert_eq!(bad["success"], false, "invalid regex is an explicit error");
    assert!(bad["error"].as_str().unwrap().contains("regex"));
}

/// Issue #311, on the wire: with `target` omitted, an explicit strict `match`
/// was overruled by query shape. `handle_request` is identifier-shaped, so the
/// unfixed server answered it from the symbol outline — a bare zero the caller
/// reads as "this identifier is not in the repository".
///
/// The second call is the guard behind the fix: an explicit `target` keeps its
/// route, and the mode it drops is now named in `meta.degraded` instead of being
/// visible only to a caller who compares `data.route` against the request.
#[test]
fn an_explicit_match_survives_an_omitted_target() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());

    let env = client.tool(
        "find",
        json!({ "query": "handle_request", "match": "regex" }),
    );
    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["route"],
        json!({ "target": "content", "match": "regex", "tier": "lexical" }),
        "an identifier-shaped query no longer overrules the requested regex"
    );
    assert_eq!(env["data"]["exhaustive"], true, "{env}");
    assert!(env["meta"]["degraded"].is_null(), "{env}");

    // `handle_request` rather than `needle`: a symbols search for `needle`
    // never returns on this fixture (see the note in the enum-validation test).
    let env = client.tool(
        "find",
        json!({ "query": "handle_request", "target": "symbols", "match": "regex" }),
    );
    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["route"]["target"], "symbols",
        "an explicit target is a deliberate choice and keeps its route: {env}"
    );
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("requested match 'regex'"),
        "the dropped mode is reported, not silent: {env}"
    );
}

/// An unimplemented enum value is refused on the wire, rather than silently read
/// as `auto`.
///
/// This is the shape the defect was found in: asking for
/// `target: "text"` — a reasonable guess at what `content` is called — returned
/// `success: true` and a **semantic** route to a caller who had asked for an
/// exhaustive literal search. The unit tests cover the parser; this covers the
/// contract an MCP client actually sees, which is where the surprise happened.
#[test]
fn find_refuses_an_enum_value_it_does_not_implement() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());

    let bad = client.tool(
        "find",
        json!({ "query": "needle", "target": "text", "match": "literal" }),
    );
    assert_eq!(bad["success"], false, "{bad}");
    let message = bad["error"].as_str().unwrap_or_default();
    assert!(message.contains("'target' must be one of"), "{message}");
    assert!(
        message.contains("content"),
        "names the real value: {message}"
    );

    for (key, bad_value) in [
        ("match", "exact"),
        ("case", "lower"),
        ("pathStyle", "abolute"),
    ] {
        let env = client.tool("find", json!({ "query": "needle", key: bad_value }));
        assert_eq!(env["success"], false, "{key}: {env}");
        assert!(
            env["error"]
                .as_str()
                .unwrap_or_default()
                .starts_with(&format!("'{key}' must be one of")),
            "{key}: {env}"
        );
    }

    // Every advertised target still answers. `handle_request` rather than
    // `needle` because a `symbols` search for `needle` never returns on this
    // fixture — an unrelated hang, tracked separately, that has nothing to do
    // with argument validation.
    for target in ["auto", "files", "content", "symbols", "structural"] {
        let ok = client.tool(
            "find",
            json!({ "query": "handle_request", "target": target }),
        );
        assert_eq!(ok["success"], true, "{target}: {ok}");
    }

    // A capitalized value is honored rather than quietly routed to auto, and
    // `data.route` echoes what was asked for.
    let folded = client.tool(
        "find",
        json!({ "query": "needle", "target": "Content", "match": "Literal" }),
    );
    assert_eq!(folded["success"], true, "{folded}");
    assert_eq!(folded["data"]["route"]["target"], "content");
    assert_eq!(folded["data"]["route"]["match"], "literal");
}

/// The regression behind the MCP-ISSUES.md report (2026-07-24): on a workspace
/// large enough for the find budget to bite, a strict scan stops after a sorted
/// prefix of the scope and the remainder is never searched. The caller read the
/// resulting short match list as "these files do not contain this code" and
/// concluded the index was broken. A truncated scan must therefore say so,
/// loudly, in the hints an agent actually reads — `meta.partial` alone was not
/// enough. A large first file exceeds the one-millisecond budget.
#[test]
fn a_scan_cut_by_the_find_budget_discloses_where_coverage_ended() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(root.join(name), "needle here\n").unwrap();
    }
    write_budget_stopper(root, "a.txt");
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nfind-budget-ms = 1\n",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);
    let env = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "match": "literal" }),
    );

    assert_eq!(
        env["success"], true,
        "a truncated scan is still a successful call: {env}"
    );
    assert_eq!(env["data"]["exhaustive"], false);
    assert_eq!(env["meta"]["partial"], true);
    assert!(!env.to_string().contains("Use load only"));

    let coverage = &env["data"]["coverage"];
    assert_eq!(coverage["complete"], false);
    assert_eq!(coverage["scannedFiles"], 0);
    assert_eq!(coverage["inScopeFiles"], 3);
    assert!(
        coverage["stoppedAt"].is_string(),
        "names where coverage ended: {coverage}"
    );

    let hints = env["data"]["hints"].as_array().unwrap();
    let first = hints.first().and_then(Value::as_str).unwrap_or_default();
    assert!(
        first.contains("INCOMPLETE SCAN"),
        "truncation is disclosed before any other hint: {hints:?}"
    );
    assert!(
        first.contains("scope.pathPrefix") && first.contains("find-budget-ms"),
        "and says how to get a complete answer: {first}"
    );
}

/// Below the 24 MiB scan cap, but too many lines to scan within one millisecond.
fn write_budget_stopper(root: &Path, path: &str) {
    let mut text = String::from("fn handle() {}\n");
    text.push_str(&"// needle here\n".repeat(1_000_000));
    std::fs::write(root.join(path), text).unwrap();
}

/// A truncated scan discloses the truncation first, whatever else it wants to say.
///
/// Truncated via the **parse cap**, which counts files rather than milliseconds.
/// The budget is the only other stop, and a clock-bound assertion is the flake
/// this repository already records in `scout-review.md`. `structural-parse-cap = 1`
/// parses exactly one file, so the first matches and the second is never read —
/// deterministic on any machine.
///
/// This test used to pin the ordering of the disclosure against a federation hint
/// that named a sibling server. Scout no longer recommends other servers, so what
/// is left to pin is that the disclosure comes first and the match survives it.
#[test]
fn a_truncated_scan_discloses_the_truncation_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Two files, so the cap of one leaves the scan genuinely incomplete. Sorted
    // order puts `a.cs` first, so the parsed one is the one that matches.
    std::fs::write(root.join("a.cs"), "class Needle { void M() { N(); } }\n").unwrap();
    std::fs::write(root.join("b.cs"), "class Other { void M() { N(); } }\n").unwrap();
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nstructural-parse-cap = 1\n",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);
    let env = client.tool("find", json!({ "query": "N()", "target": "structural" }));
    let hints = env["data"]["hints"].as_array().unwrap();
    assert_eq!(env["data"]["matches"][0]["language"], "csharp", "{env}");
    assert!(
        hints
            .first()
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("INCOMPLETE SCAN"),
        "the scan was truncated and said so first: {hints:?}"
    );
    // Nothing in a response points the caller at another server any more.
    assert!(
        hints
            .iter()
            .filter_map(Value::as_str)
            .all(|h| !h.contains("glider find_references") && !h.contains("is installed")),
        "no hint recommends a sibling server: {hints:?}"
    );
}

/// The second half of the same report: `match: "word"` wraps the query in
/// `\b…\b` and smart-case makes a capitalized query case-sensitive, so
/// searching `Scorm` over a codebase full of `ScormEngine`/`SCORM` honestly
/// returns nothing — and reads as "no such code". The empty result must carry
/// the explanation.
/// Issue #469: scout indexes one root. Asked about code that lives in a
/// *different* tree, a strict scan returns `success: true`, `matches: []` and
/// complete coverage — the exact shape of "this code does not exist". An agent
/// reading that draws a confident false negative, and the only thing that would
/// have revealed the mistake was a `server_status` call nothing prescribed.
///
/// Both trees below are real and both contain the query; only one is indexed.
/// The answer must carry enough to tell "not here" from "not anywhere".
#[test]
fn a_search_over_the_wrong_root_says_which_root_it_searched() {
    let indexed = tempfile::tempdir().unwrap();
    std::fs::write(indexed.path().join("a.cs"), "class Unrelated {}\n").unwrap();

    // The tree the caller actually meant, never indexed by this instance.
    let meant = tempfile::tempdir().unwrap();
    std::fs::write(meant.path().join("b.cs"), "class PersistenceMarker {}\n").unwrap();

    let mut client = McpClient::spawn(indexed.path());
    let env = client.tool(
        "find",
        json!({ "query": "PersistenceMarker", "target": "content", "match": "literal" }),
    );

    // Still an honest empty result — scout does not guess or widen.
    assert_eq!(env["success"], true, "{env}");
    assert_eq!(env["data"]["matches"], json!([]));
    assert_eq!(env["data"]["exhaustive"], true);
    assert_eq!(env["data"]["coverage"]["complete"], true);

    // But no longer an ambiguous one.
    let root = env["data"]["scope"]["root"].as_str().unwrap();
    assert!(
        !root.contains('\\'),
        "forward slashes, matching server_status: {root}"
    );
    let hints = env["data"]["hints"].as_array().unwrap();
    let named = hints.iter().any(|h| h.as_str().unwrap().contains(root));
    assert!(named, "a zero-hit hint names the searched root: {hints:?}");

    // The root reported is the indexed tree, not the one the query was about.
    let status = client.tool("server_status", json!({}));
    assert_eq!(
        status["data"]["root"], env["data"]["scope"]["root"],
        "find and server_status report the same root, byte for byte"
    );
    assert!(
        !root.contains(meant.path().file_name().unwrap().to_str().unwrap()),
        "the reported root is the tree scout indexed, not the tree asked about"
    );
}

#[test]
fn a_zero_hit_word_search_explains_the_boundary_and_case_rules() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.cs"),
        "class ScormEngine {}\n// SCORM package\n",
    )
    .unwrap();
    let mut client = McpClient::spawn(dir.path());
    let env = client.tool(
        "find",
        json!({ "query": "Scorm", "target": "content", "match": "word" }),
    );

    assert_eq!(env["data"]["matches"], json!([]));
    assert_eq!(
        env["data"]["exhaustive"], true,
        "the scope was fully covered — the query is what missed, not the scan"
    );
    let hints = env["data"]["hints"].as_array().unwrap();
    let hint = hints
        .iter()
        .filter_map(Value::as_str)
        .find(|h| h.contains("word"))
        .unwrap_or_else(|| panic!("no word-mode hint: {hints:?}"));
    assert!(
        hint.contains("ScormEngine") && hint.contains("SCORM"),
        "names both traps concretely: {hint}"
    );
    assert!(
        hint.contains("literal") && hint.contains("insensitive"),
        "and offers the retries that would work: {hint}"
    );
}

#[test]
fn symbols_target_answers_natively_with_symbol_objects() {
    // B3.1: target=symbols is a real tree-sitter declaration outline for the
    // shipped grammars now, not the lexical-fuzzy fallback. `main` matches the
    // Rust free function and (case-insensitively) the C# method.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Scoped to the shipped grammars so the whole scope is covered natively; the
    // mixed-scope disclosure (grammar-less files in scope) is exercised below.
    let env = client.tool(
        "find",
        json!({ "query": "main", "target": "symbols", "scope": { "languages": ["rust", "csharp"] } }),
    );

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["route"],
        json!({ "target": "symbols", "match": "symbols", "tier": "treesitter" }),
        "a native symbol tier answered (invariant 9)"
    );
    assert_eq!(
        env["meta"]["degraded"],
        Value::Null,
        "a native answer over a fully-covered scope is not a degradation"
    );
    assert_eq!(env["data"]["exhaustive"], true);

    let matches = env["data"]["matches"].as_array().unwrap();
    let by_name = |n: &str| {
        matches
            .iter()
            .find(|m| m["symbol"]["name"] == n)
            .unwrap_or_else(|| panic!("no symbol {n} in {matches:?}"))
    };

    // The Rust free function: kind function, no container.
    let main = by_name("main");
    assert_eq!(main["path"], "rust/src/main.rs");
    assert_eq!(main["symbol"]["kind"], "function");
    assert_eq!(main["symbol"]["container"], Value::Null);
    assert!(
        main.get("score").is_none(),
        "an outline is deterministic, not ranked (invariant 5)"
    );

    // The C# method, carrying its enclosing type as container — read straight
    // from the parse tree, no compiler.
    let cs_main = by_name("Main");
    assert_eq!(cs_main["path"], "cs/Program.cs");
    assert_eq!(cs_main["symbol"]["kind"], "method");
    assert_eq!(cs_main["symbol"]["container"], "Program");
}

#[test]
fn symbols_target_degrades_when_no_grammar_covers_scope() {
    // Invariant 7: a symbols query never errors. Scoped to a language with no
    // shipped grammar it falls back to the lexical fuzzy identifier search and
    // says so — and fabricates no symbol objects.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({
            "query": "handle_request",
            "target": "symbols",
            "scope": { "languages": ["yaml"] }
        }),
    );

    assert_eq!(env["success"], true, "never an error: {env}");
    assert_eq!(env["data"]["route"]["target"], "symbols");
    assert_eq!(
        env["data"]["route"]["tier"], "lexical",
        "the answering tier is reported, not the requested one"
    );
    assert_eq!(env["data"]["route"]["match"], "fuzzy");
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("no grammar for this scope"),
        "the reason is stated: {degraded}"
    );
    for m in env["data"]["matches"].as_array().unwrap() {
        assert!(
            m.get("symbol").is_none_or(Value::is_null),
            "the fuzzy fallback fabricates no symbol objects"
        );
    }
}

#[test]
fn symbols_native_discloses_uncovered_languages_in_mixed_scope() {
    // A native symbol answer over a scope that also contains grammar-less files
    // (after B3.2 most languages have grammars; the fixture's markdown/yaml do
    // not) must not claim to be exhaustive over files the outline never parsed.
    // It answers natively for the grammar files and discloses the uncovered
    // languages, rather than silently dropping e.g. a markdown heading and
    // reporting a complete result.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Unscoped: the whole polyglot fixture. rust/ts/cs/python/go have grammars;
    // markdown and yaml do not.
    let env = client.tool("find", json!({ "query": "main", "target": "symbols" }));

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["route"]["tier"], "treesitter",
        "the native tier still answered for the grammar-backed files"
    );
    assert_eq!(
        env["data"]["exhaustive"], false,
        "grammar-less files in scope were not covered, so not exhaustive"
    );
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("no shipped grammar") && degraded.contains("markdown"),
        "the uncovered language is named: {degraded}"
    );
    // The native answer still stands for the covered files.
    let matches = env["data"]["matches"].as_array().unwrap();
    assert!(
        matches.iter().any(|m| m["symbol"]["name"] == "main"),
        "rust `main` is still returned natively: {matches:?}"
    );

    // Coverage must agree with `exhaustive: false`. Counting only the grammared
    // files would report scannedFiles == inScopeFiles and complete: true over a
    // scope whose markdown/yaml files were never opened.
    let coverage = &env["data"]["coverage"];
    assert_eq!(
        coverage["complete"], false,
        "files the caller asked about went unread, so coverage is not complete: {coverage}"
    );
    assert!(
        coverage["scannedFiles"].as_u64().unwrap() < coverage["inScopeFiles"].as_u64().unwrap(),
        "inScopeFiles is the caller's scope, not the tier's reach: {coverage}"
    );
    assert!(
        coverage["stoppedAt"].is_null(),
        "nothing cut the scan short — it simply could not read every file: {coverage}"
    );
    let hints = env["data"]["hints"].as_array().unwrap();
    assert!(
        hints
            .iter()
            .filter_map(Value::as_str)
            .any(|h| h.contains("PARTIAL SCOPE")),
        "and the shortfall is stated, not left to be inferred from two numbers: {hints:?}"
    );
}

/// A structural scan cut by `limits.structural-parse-cap` must say so and point at
/// that setting. Inferring the reason from `totalIsFloor` got this wrong — the parse
/// cap sets neither the floor nor a count, so it read as a time-budget cut and the
/// hint told callers to raise `find-budget-ms`, which cannot make the scan complete.
#[test]
fn a_scan_cut_by_the_parse_cap_names_the_parse_cap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.rs", "b.rs", "c.rs"] {
        std::fs::write(root.join(name), "fn handle() {}\n").unwrap();
    }
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nstructural-parse-cap = 1\n",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);
    let env = client.tool(
        "find",
        json!({ "query": "fn $NAME() { $$$ }", "target": "structural" }),
    );

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(env["data"]["route"]["tier"], "structural");
    assert_eq!(env["data"]["exhaustive"], false);
    assert_eq!(env["data"]["coverage"]["complete"], false);

    let hint = env["data"]["hints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|h| h.contains("INCOMPLETE SCAN"))
        .unwrap_or_else(|| panic!("no truncation hint: {env}"));
    assert!(
        hint.contains("parse cap") && hint.contains("limits.structural-parse-cap"),
        "names the limit that actually stopped it: {hint}"
    );
    assert!(
        !hint.contains("limits.find-budget-ms"),
        "and never offers the time budget as the remedy: {hint}"
    );
}

#[test]
fn symbols_target_answers_natively_for_added_languages() {
    // B3.2: the outline now covers python/go/java/javascript/ruby too. Prove the
    // wire path routes an added language natively (route.tier "treesitter"),
    // scoping to the covered language so it is a clean, fully-covered answer.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());

    // Python — the fixture's `def handle_request` (a free function).
    let py = client.tool(
        "find",
        json!({ "query": "handle_request", "target": "symbols", "scope": { "languages": ["python"] } }),
    );
    assert_eq!(py["data"]["route"]["tier"], "treesitter");
    assert_eq!(py["meta"]["degraded"], Value::Null);
    let m = py["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"] == "py/tool.py")
        .unwrap_or_else(|| panic!("no python symbol: {}", py["data"]["matches"]));
    assert_eq!(m["symbol"]["name"], "handle_request");
    assert_eq!(m["symbol"]["kind"], "function");

    // Go — a method whose container is its pointer receiver type, resolved from
    // the parse tree end-to-end.
    let go = client.tool(
        "find",
        json!({ "query": "Resize", "target": "symbols", "scope": { "languages": ["go"] } }),
    );
    let m = go["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"] == "go/widget.go")
        .unwrap_or_else(|| panic!("no go symbol: {}", go["data"]["matches"]));
    assert_eq!(m["symbol"]["kind"], "method");
    assert_eq!(m["symbol"]["container"], "Widget");
}

#[test]
fn scope_filters_apply() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "scope": { "pathPrefix": "rust" } }),
    );
    let paths: Vec<&str> = env["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(
        !paths.is_empty() && paths.iter().all(|p| p.starts_with("rust/")),
        "{paths:?}"
    );

    let env = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "scope": { "languages": ["markdown"] } }),
    );
    let paths: Vec<&str> = env["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["docs/notes.md"], "language scope");
}

#[test]
fn scope_globs_accept_backslashes() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Backslash separators must match the same forward-slash workspace paths.
    let env = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "scope": { "globs": ["rust\\**\\*.rs"] } }),
    );
    let paths: Vec<&str> = env["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(
        !paths.is_empty() && paths.iter().all(|p| p.starts_with("rust/")),
        "backslash glob matched: {paths:?}"
    );
}

#[test]
fn scoped_fuzzy_finds_in_scope_matches() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // A fuzzy content query narrowed to python — the in-scope hit must not be
    // lost behind the global top-N.
    let env = client.tool(
        "find",
        json!({ "query": "handle_request", "target": "content", "match": "fuzzy", "scope": { "languages": ["python"] } }),
    );
    assert_eq!(env["success"], true);
    let paths: Vec<&str> = env["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.iter().all(|p| p.ends_with(".py")),
        "only python hits: {paths:?}"
    );
}

#[test]
fn freshness_edit_then_find_without_sync() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Warm the index.
    let env = client.tool(
        "find",
        json!({ "query": "brand_new_marker", "target": "content" }),
    );
    assert_eq!(env["data"]["paging"]["total"], 0);

    std::fs::write(
        fx.path().join("fresh_file.rs"),
        "// brand_new_marker lives here\n",
    )
    .unwrap();

    // Invariant 6(b): once the watcher delivers the create, the file is
    // visible without calling sync. Delivery latency is the one async step —
    // poll briefly rather than sleeping a fixed amount.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let env = client.tool(
            "find",
            json!({ "query": "brand_new_marker", "target": "content" }),
        );
        let total = env["data"]["paging"]["total"].as_u64().unwrap();
        if total == 1 {
            let m = &env["data"]["matches"][0];
            assert_eq!(m["path"], "fresh_file.rs");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fresh file never became visible"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn sync_and_server_status_shapes() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool("server_status", json!({}));
    assert_eq!(env["success"], true);
    let data = &env["data"];
    // Which build is answering. The handshake reports the same constant, and
    // `initialize` pins that side; a caller who only calls tools never sees the
    // handshake, which is the case this field exists for.
    assert_eq!(
        data["version"],
        env!("CARGO_PKG_VERSION"),
        "server_status names the running build"
    );
    // >= 8 requires at least one hidden file (.gitignore, .github/…) counted:
    // the fixture has 7 non-hidden indexable files (W1 indexes hidden too).
    assert!(data["indexedFiles"].as_u64().unwrap() >= 8);
    assert_eq!(data["tiers"]["lexical"]["available"], true);
    assert_eq!(data["tiers"]["structural"]["available"], true);
    assert_eq!(
        data["tiers"]["structural"]["grammars"],
        json!([
            "rust",
            "typescript",
            "csharp",
            "javascript",
            "python",
            "go",
            "java",
            "ruby",
            "markdown"
        ]),
        "the tier advertises exactly the grammars this build links"
    );
    assert_eq!(
        data["tiers"]["semantic"]["available"], false,
        "no model configured in the default fixture, so the tier is off"
    );
    assert_eq!(data["tiers"]["lsp"]["available"], false);
    assert_eq!(data["license"]["tier"], "free");
    assert_eq!(data["telemetry"]["enabled"], false, "--no-telemetry run");
    assert!(data["watcher"]["active"].is_boolean());
    assert!(
        !data["root"].as_str().unwrap().contains('\\'),
        "forward slashes everywhere"
    );

    // The scope rules behind `indexedFiles`. Case folding is reported because
    // its failure mode is invisible otherwise — a lowercase `.gitignore` rule
    // against capitalized directories quietly indexed a tree git had ignored
    // — which is equally the argument for asserting the field
    // survives a refactor. The fixture is a bare directory with no `.git`, so
    // detection finds nothing and the honest answer is "not folding, because
    // the repository never said to".
    let membership = &data["membership"];
    assert_eq!(membership["gitignoreCaseInsensitive"], false);
    assert_eq!(
        membership["gitignoreCaseSource"], "default (no git core.ignorecase found)",
        "the fixture is a bare directory with no `.git`, so nothing was detected \
         — reporting `git core.ignorecase` here would send a user to edit a \
         setting that does not exist"
    );
    assert_eq!(membership["indexHidden"], true);
    assert_eq!(membership["extraIgnoreGlobs"], 0);

    let env = client.tool("sync", json!({ "full": true }));
    assert_eq!(env["success"], true);
    assert_eq!(env["data"]["rescanned"], true);
    assert!(
        env["data"]["indexRevision"].as_u64().unwrap() >= 1,
        "full rebuild bumps unconditionally"
    );
}

#[test]
fn structural_find_answers_natively_and_echoes_the_structural_tier() {
    // B3: the first non-lexical tier. `main` is the pattern's literal token, so
    // the 1.3MB filler fixture is never even parsed.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Scoped to the grammar-backed language so this test isolates the native
    // answer; the mixed-scope case is covered by the sibling test below.
    let env = client.tool(
        "find",
        json!({
            "query": "fn main() { $$$ }",
            "target": "structural",
            "scope": { "languages": ["rust"] }
        }),
    );

    assert_eq!(env["success"], true);
    assert_eq!(
        env["data"]["route"],
        json!({ "target": "structural", "match": "structural", "tier": "structural" }),
        "the route echoes what actually answered (invariant 9)"
    );
    assert_eq!(
        env["meta"]["degraded"],
        Value::Null,
        "a native structural answer over a fully covered scope is not a degradation"
    );
    assert_eq!(env["data"]["exhaustive"], true);

    let matches = env["data"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "one fn main in the fixture: {matches:?}");
    assert_eq!(matches[0]["path"], "rust/src/main.rs");
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["column"], 1);
    assert_eq!(
        matches[0]["nodeKind"], "function_item",
        "structural matches name the construct they matched"
    );
    assert_eq!(matches[0]["language"], "rust");
    assert!(
        matches[0].get("score").is_none(),
        "structural is deterministic, not ranked: no score (invariant 5)"
    );
}

#[test]
fn a_utf16_file_is_searched_and_not_reported_as_a_complete_scan_of_nothing() {
    // UTF-16 text holds a NUL byte in most characters, so the binary rule
    // rejected these files. The scan still answered `exhaustive: true`.
    // PowerShell writes UTF-16 by default. A tracked script therefore reported
    // "not found" for a string it contains, and it gave a completeness
    // guarantee with the answer. The coverage contract exists to prevent this.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let line = "$connection.Dispose();
";

    std::fs::write(root.join("utf8.ps1"), line).expect("write utf8");
    let mut utf16 = vec![0xFF, 0xFE];
    for unit in line.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(root.join("utf16.ps1"), &utf16).expect("write utf16");

    let mut client = McpClient::spawn(root);
    let env = client.tool(
        "find",
        json!({
            "query": "Dispose",
            "target": "content",
            "match": "word",
            "case": "sensitive"
        }),
    );

    assert_eq!(env["success"], true);
    assert_eq!(
        env["data"]["exhaustive"], true,
        "both files are readable text, so the scan is complete: {env}"
    );

    let hit_paths: Vec<&str> = env["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect();
    assert!(
        hit_paths.contains(&"utf16.ps1"),
        "the UTF-16 file holds the match and must report it: {hit_paths:?}"
    );
    assert!(
        hit_paths.contains(&"utf8.ps1"),
        "the UTF-8 control still matches: {hit_paths:?}"
    );
    assert_eq!(
        env["data"]["paging"]["total"], 2,
        "one match in each encoding, counted once each: {env}"
    );
}

#[test]
fn the_structural_hint_example_matches_real_code() {
    // A zero-hit structural search prints a worked example. The first one
    // shipped -- `class $C { void $NAME() { $$$ } }` -- returned zero itself
    // against a class that plainly had methods, because a pattern matches a
    // node's whole shape: a body written with one member matches a class with
    // exactly one member, and a pattern with no modifiers does not match a
    // declaration that has them. A hint that sends the caller to another empty
    // result is worse than no hint, since a zero-hit structural answer is
    // already indistinguishable from "this code does not exist".
    //
    // So the example is not asserted as a string. It is extracted from whatever
    // the server printed and run: the hint cannot drift back into being wrong
    // without this failing.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::write(
        root.join("Widget.cs"),
        r#"namespace Demo
{
    public class Widget
    {
        public void Reset()
        {
            Log("reset");
        }

        public void Configure(int size)
        {
            Log(size);
        }
    }
}
"#,
    )
    .expect("write fixture");
    let mut client = McpClient::spawn(root);

    // A pattern that compiles and describes a construct the fixture does not
    // have. A method pattern would also return zero today, but for a reason
    // that could change: if a grammar update ever matches one, this test would
    // fail while the hint it checks is still correct. The fixture has no
    // interface, and that stays true.
    let miss = client.tool(
        "find",
        json!({ "query": "public interface $I { $$$ }", "target": "structural" }),
    );
    assert_eq!(
        miss["data"]["route"]["tier"], "structural",
        "the trigger pattern must compile, or this tests the fallback instead: {miss}"
    );
    assert_eq!(miss["data"]["paging"]["total"], 0);
    assert_eq!(
        miss["data"]["exhaustive"], true,
        "the hint is gated on an exhaustive scan, so this must be one"
    );
    let hint = miss["data"]["hints"]
        .as_array()
        .expect("hints array")
        .iter()
        .filter_map(Value::as_str)
        .find(|h| h.starts_with("no structural matches"))
        .expect("the zero-hit structural hint")
        .to_string();

    let example = hint
        .split('`')
        .nth(1)
        .expect("the hint delimits its worked example with backticks");

    let hit = client.tool("find", json!({ "query": example, "target": "structural" }));
    assert_eq!(
        hit["success"], true,
        "the hint's own example must at least compile: {hit}"
    );
    // A pattern that stops compiling still holds the literal `public class`,
    // and `find` then degrades to a lexical search that matches this file.
    // Without this check the test passes while the example is broken.
    assert_eq!(
        hit["data"]["route"]["tier"], "structural",
        "the example must be answered by the structural tier, not a lexical fallback: {hit}"
    );
    assert_eq!(
        hit["meta"]["degraded"],
        Value::Null,
        "a degraded answer means the example no longer compiles: {hit}"
    );
    let found = hit["data"]["matches"].as_array().expect("matches array");
    assert!(
        !found.is_empty(),
        "the hint recommends `{example}`, which found nothing in a file it describes: {hit}"
    );
    assert_eq!(
        found[0]["nodeKind"], "method_declaration",
        "a structural match names the construct it matched: {hit}"
    );
}

#[test]
fn a_large_result_set_reports_an_exact_total_and_pages_to_the_end() {
    // What the removed match cap cost: a strict search stopped counting at
    // `strict-count-cap`, so `total` came back a floor and no caller could ask
    // how many matches a repository actually holds. ripgrep answers that, and a
    // comparison against a tool that cannot is not a comparison.
    //
    // Fifty matches and a ten-wide window prove the property without a fixture
    // big enough to be slow: the total is exact, nothing is a floor, and the
    // last match is reachable by paging.
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let content: String = (1..=50)
        .map(|n| {
            format!(
                "NEEDLE_{n}
"
            )
        })
        .collect();
    std::fs::write(root.join("data.txt"), content).expect("write fixture");
    // The setting is obsolete now. Set it anyway: a workspace that still carries
    // it must keep starting, and must not have its scan bounded by it.
    let cfg = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg).expect("config dir");
    std::fs::write(
        cfg.join("config.toml"),
        "[limits]
strict-count-cap = 20
",
    )
    .expect("write config");

    let mut client = McpClient::spawn(root);
    let page = |client: &mut McpClient, skip: usize| {
        client.tool(
            "find",
            json!({
                "query": "NEEDLE_",
                "target": "content",
                "match": "literal",
                "skip": skip,
                "take": 10
            }),
        )
    };

    let first = page(&mut client, 0);
    assert_eq!(first["data"]["matches"].as_array().unwrap().len(), 10);
    assert_eq!(
        first["data"]["paging"]["total"], 50,
        "the total counts every match, not the first {{cap}}: {first}"
    );
    assert_eq!(
        first["data"]["paging"]["totalIsFloor"], false,
        "an exhaustive scan never reports a floor: {first}"
    );
    assert_eq!(
        first["data"]["exhaustive"], true,
        "nothing stopped this scan: {first}"
    );

    // Past where the old cap sat, and on to the end.
    let second = page(&mut client, 20);
    let got = second["data"]["matches"].as_array().unwrap();
    assert_eq!(got.len(), 10, "{second}");
    assert!(
        got[0]["preview"].as_str().unwrap().contains("NEEDLE_21"),
        "the window advances with skip: {second}"
    );

    let last = page(&mut client, 40);
    let tail = last["data"]["matches"].as_array().unwrap();
    assert!(
        tail.last().unwrap()["preview"]
            .as_str()
            .unwrap()
            .contains("NEEDLE_50"),
        "the final match is reachable: {last}"
    );
    assert_eq!(
        last["data"]["paging"]["hasMore"], false,
        "the last page says it is the last: {last}"
    );

    // And the obsolete setting is reported so an operator can drop it.
    let status = client.tool("server_status", json!({}));
    let obsolete = status["data"]["obsoleteSettings"].as_array().unwrap();
    assert!(
        obsolete
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s.contains("strict-count-cap")),
        "a config that still sets the cap is told it does nothing: {status}"
    );
}

#[test]
fn structural_native_discloses_uncovered_languages_in_mixed_scope() {
    // The sibling of `symbols_native_discloses_uncovered_languages_in_mixed_scope`,
    // and the regression guard for a real defect: structural filtered its scope
    // down to the grammar-backed files, searched those, and reported
    // `exhaustive: true` — so a caller could read "no match" over files that were
    // never opened. The tier still answers natively for what it can parse; what
    // changes is that it stops claiming to have covered the rest.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Unscoped: the polyglot fixture also holds markdown and yaml, which have no
    // shipped grammar.
    let env = client.tool(
        "find",
        json!({ "query": "fn main() { $$$ }", "target": "structural" }),
    );

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["route"]["tier"], "structural",
        "the native tier still answered for the grammar-backed files"
    );
    assert_eq!(
        env["data"]["exhaustive"], false,
        "grammar-less files in scope were never searched, so not exhaustive"
    );
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("no shipped grammar") && degraded.contains("markdown"),
        "the uncovered language is named: {degraded}"
    );
    // Must not read as the wholesale fallback, which is a different situation
    // with a different remedy.
    assert!(
        !degraded.contains("no grammar for this scope"),
        "partial coverage is not the wholesale degrade: {degraded}"
    );

    // The native answer still stands for the covered files.
    let matches = env["data"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "one fn main in the fixture: {matches:?}");
    assert_eq!(matches[0]["path"], "rust/src/main.rs");

    // Coverage must agree with `exhaustive: false` rather than counting only the
    // files the tier chose to open.
    let coverage = &env["data"]["coverage"];
    assert_eq!(
        coverage["complete"], false,
        "files the caller asked about went unsearched: {coverage}"
    );
    assert!(
        coverage["scannedFiles"].as_u64().unwrap() < coverage["inScopeFiles"].as_u64().unwrap(),
        "the denominator is the caller's scope, not the grammared subset: {coverage}"
    );
    assert!(
        coverage["stoppedAt"].is_null(),
        "nothing cut the scan short — this is a coverage gap, not a truncation: {coverage}"
    );

    // The disclosure names the languages this answer actually covered, not
    // every grammar linked into the binary — the fixture scope has no ruby.
    assert!(
        !degraded.contains("ruby"),
        "covered languages come from the scope, not the build: {degraded}"
    );

    // And the caller is told how to reach the rest — with a query that can
    // actually match. Retrying the *pattern* under match: "literal" would
    // search for `$$$` verbatim and find nothing, so the hint must carry the
    // pattern's literal fragment instead.
    let hints = env["data"]["hints"].as_array().unwrap();
    let retry = hints
        .iter()
        .filter_map(Value::as_str)
        .find(|h| h.contains("uncovered languages"))
        .unwrap_or_else(|| panic!("a retry route is offered: {hints:?}"));
    assert!(
        retry.contains("query:") && retry.contains("fn main"),
        "the retry names the literal fragment to search for, not the pattern: {retry}"
    );
}

#[test]
fn structural_discloses_grammars_the_pattern_cannot_compile_for() {
    // A pattern is written against one grammar's syntax, so a scope can hold
    // grammars it does not compile for. `search` skips those files — and counted
    // them scanned before doing so — which let the response claim
    // `exhaustive: true` *and* `coverage.complete: true` over a file it never
    // matched against. That is worse than the grammar-less gap, because even the
    // coverage counters agreed with the lie.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // `impl $T { $$$ }` compiles for rust but not for csharp; both are in the
    // fixture and both have shipped grammars.
    let env = client.tool(
        "find",
        json!({
            "query": "impl $T { $$$ }",
            "target": "structural",
            "scope": { "languages": ["rust", "csharp"] }
        }),
    );

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["route"]["tier"], "structural",
        "rust still answers natively"
    );
    assert_eq!(
        env["data"]["exhaustive"], false,
        "the csharp file was never matched against"
    );
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("does not compile for") && degraded.contains("csharp"),
        "the reason is the pattern, not a missing grammar: {degraded}"
    );
    let coverage = &env["data"]["coverage"];
    assert_eq!(
        coverage["complete"], false,
        "counters must agree with exhaustive: false: {coverage}"
    );
    assert!(
        coverage["scannedFiles"].as_u64().unwrap() < coverage["inScopeFiles"].as_u64().unwrap(),
        "a skipped file is not a scanned file: {coverage}"
    );
}

#[test]
fn structural_counts_unrecognized_files_as_uncovered() {
    // `coverage.inScopeFiles` counts every scoped file, so a file whose language
    // is not recognized at all (no extension, or one no tier maps) is still a
    // file the caller asked about and this tier never opened. Leaving it out of
    // the gap reproduced the exact `exhaustive: true` / `complete: false`
    // contradiction this work exists to remove.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // The fixture's binary blob has an extension no language maps to.
    let env = client.tool(
        "find",
        json!({
            "query": "fn main() { $$$ }",
            "target": "structural",
            "scope": { "globs": ["rust/src/main.rs", "assets_blob.bin"] }
        }),
    );

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(
        env["data"]["exhaustive"], false,
        "an unrecognized in-scope file was never read"
    );
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("no recognized language"),
        "the gap is disclosed even without a language to name: {degraded}"
    );
    assert_eq!(
        env["data"]["coverage"]["complete"], false,
        "and the counters agree"
    );
}

#[test]
fn structural_take_is_clamped_to_the_configured_maximum() {
    // The response cap is a hard limit on every route, not just the lexical
    // ones: an unclamped take would serialize thousands of match objects.
    let fx = fixture();
    let many: String = (0..250).map(|i| format!("fn gen{i}() {{}}\n")).collect();
    std::fs::write(fx.path().join("rust/src/gen.rs"), many).unwrap();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({
            "query": "fn $NAME() {}",
            "target": "structural",
            "scope": { "pathPrefix": "rust/src" },
            "take": 10_000
        }),
    );

    assert_eq!(env["data"]["route"]["tier"], "structural");
    assert_eq!(
        env["data"]["matches"].as_array().unwrap().len(),
        200,
        "clamped to limits.take_max, not the requested 10000"
    );
    assert_eq!(env["data"]["paging"]["take"], 200);
    assert_eq!(
        env["data"]["paging"]["total"], 250,
        "the true total is still reported"
    );
    assert_eq!(env["data"]["paging"]["hasMore"], true);
    assert!(
        env["data"]["hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h.as_str().unwrap_or_default().contains("take clamped")),
        "and the clamp is stated, not silent: {}",
        env["data"]["hints"]
    );
}

#[test]
fn structural_degrades_honestly_when_no_grammar_covers_the_scope() {
    // Invariant 7: a structural query never errors. Scoped to a language with
    // no grammar, it falls back to the pattern's literal fragment and says so.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({
            "query": "fn $NAME() { $$$ }",
            "target": "structural",
            "scope": { "languages": ["yaml"] }
        }),
    );

    assert_eq!(env["success"], true, "never an error: {env}");
    assert_eq!(env["data"]["route"]["target"], "structural");
    assert_eq!(
        env["data"]["route"]["tier"], "lexical",
        "the answering tier is reported, not the requested one"
    );
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("no grammar for this scope"),
        "the reason is stated: {degraded}"
    );
    assert!(
        degraded.contains("rust") && degraded.contains("csharp"),
        "and it names what this build can parse: {degraded}"
    );
}

#[test]
fn the_tier_is_off_without_any_flag_and_says_how_to_turn_it_on() {
    // The default path, which is what nearly every caller gets. `available:
    // false` is only useful if the reason names the way in.
    let fx = fixture();
    let mut client = McpClient::launch(fx.path(), &[]);
    let env = client.tool("server_status", json!({}));

    let semantic = &env["data"]["tiers"]["semantic"];
    assert_eq!(semantic["available"], false, "{env}");
    let reason = semantic["reason"].as_str().unwrap_or_default();
    assert!(
        // "pass --semantic", not "--semantic": the latter is a substring of the
        // obsolete "--no-semantic" and would pass against the old wording.
        reason.contains("pass --semantic") && reason.contains("semantic.enabled = true"),
        "names the way in: {reason}"
    );
    assert!(
        env["data"]["obsoleteSettings"]
            .as_array()
            .is_some_and(|v| v.is_empty()),
        "a default launch has nothing to clean up: {env}"
    );

    // And search still works, degrading honestly rather than erroring.
    let found = client.tool(
        "find",
        json!({ "query": "handle_request", "target": "semantic" }),
    );
    assert_eq!(found["success"], true, "{found}");
    assert_eq!(found["data"]["route"]["tier"], "lexical");
}

#[test]
fn the_obsolete_no_semantic_flag_still_works_and_says_it_can_go() {
    // Rejecting it outright would stop every config written against the
    // on-by-default era from starting, so it is honoured - and reported, so the
    // operator learns it can go.
    let fx = fixture();
    let mut client = McpClient::launch(fx.path(), &["--no-semantic"]);
    let env = client.tool("server_status", json!({}));

    assert_eq!(
        env["data"]["tiers"]["semantic"]["available"], false,
        "{env}"
    );
    let obsolete = env["data"]["obsoleteSettings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        obsolete
            .iter()
            .any(|s| s.as_str().is_some_and(|s| s.contains("--no-semantic"))),
        "the obsolete flag is named: {env}"
    );
}

#[test]
fn an_effective_no_semantic_flag_is_not_called_obsolete() {
    // The flag is only obsolete when dropping it changes nothing. Here the
    // config enables the tier, so the flag is the only thing holding it down --
    // advising its removal would mean advising a model download and a full
    // embed on the next start.
    let fx = fixture();
    let scout_dir = fx.path().join(".glider").join("scout");
    std::fs::create_dir_all(&scout_dir).unwrap();
    std::fs::write(
        scout_dir.join("config.toml"),
        "[semantic]
enabled = true
",
    )
    .unwrap();

    let mut client = McpClient::launch(fx.path(), &["--no-semantic"]);
    let env = client.tool("server_status", json!({}));

    assert_eq!(
        env["data"]["tiers"]["semantic"]["available"], false,
        "the flag still forces the tier off: {env}"
    );
    let obsolete = env["data"]["obsoleteSettings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !obsolete
            .iter()
            .any(|s| s.as_str().is_some_and(|s| s.contains("--no-semantic"))),
        "an effective flag must not be advertised as removable: {env}"
    );
}

#[test]
fn semantic_target_degrades_when_no_model() {
    // Semantic off for this process (the harness passes --no-semantic), so
    // target=semantic degrades to lexical fuzzy content — never an error
    // (invariant 7). The same degradation covers "on but no model yet", which is
    // what a real first start looks like until provisioning finishes.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({ "query": "handle_request", "target": "semantic" }),
    );

    assert_eq!(env["success"], true, "never an error: {env}");
    assert_eq!(env["data"]["route"]["target"], "semantic");
    assert_eq!(
        env["data"]["route"]["tier"], "lexical",
        "the answering tier is reported, not the requested one"
    );
    assert_eq!(env["data"]["route"]["match"], "fuzzy");
    let degraded = env["meta"]["degraded"].as_str().unwrap_or_default();
    assert!(
        degraded.contains("semantic tier unavailable"),
        "the reason is stated: {degraded}"
    );
    // The degradation is lexical fuzzy content: ranked, scored, never exhaustive.
    assert_eq!(env["data"]["exhaustive"], false);
    let matches = env["data"]["matches"].as_array().unwrap();
    assert!(
        !matches.is_empty(),
        "fuzzy content finds handle_request: {env}"
    );
    assert!(
        matches[0]["score"].is_number(),
        "degraded fuzzy results carry a score"
    );
}

#[test]
fn semantic_model_is_downloaded_and_verified_when_absent() {
    // The provisioning path end to end, against the real pinned revision. Gated
    // on SCOUT_TEST_DOWNLOAD because it pulls ~90 MB. The tier is off by
    // default, and `spawn` also passes --no-semantic, so nothing reaches the
    // network unless a test opts in the way this one does.
    if std::env::var("SCOUT_TEST_DOWNLOAD").as_deref() != Ok("1") {
        eprintln!("skipping: set SCOUT_TEST_DOWNLOAD=1 to exercise the real model download");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("handler.rs"),
        "fn handle_request(req: Request) -> Response {\n    route(req)\n}\n",
    )
    .unwrap();
    // An empty model dir: nothing is present, so the tier must provision it.
    let models = tempfile::tempdir().unwrap();
    let model_path = models.path().to_string_lossy().replace('\\', "/");
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("[semantic]\nenabled = true\nmodel-path = \"{model_path}\"\n"),
    )
    .unwrap();

    let mut client = McpClient::spawn_with_semantic(root);
    // Downloading ~90 MB then loading it; generous budget, polled. A reason that
    // is not "still working on it" is terminal, so surface it immediately rather
    // than waiting out the whole budget.
    let mut status = json!(null);
    for _ in 0..600 {
        status = client.tool("server_status", json!({}));
        let tier = &status["data"]["tiers"]["semantic"];
        if tier["available"] == json!(true) {
            break;
        }
        let reason = tier["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("downloading") || reason.contains("loading"),
            "provisioning failed: {status}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(
        status["data"]["tiers"]["semantic"]["available"],
        json!(true),
        "the model provisioned and the tier came up: {status}"
    );

    // Every file landed, at its full size — a truncated download must never
    // reach the model directory.
    for (name, bytes) in [
        ("config.json", 737u64),
        ("tokenizer.json", 711_649),
        ("model.safetensors", 90_272_656),
    ] {
        let p = models.path().join(name);
        assert!(p.is_file(), "{name} was installed");
        assert_eq!(
            std::fs::metadata(&p).unwrap().len(),
            bytes,
            "{name} is complete"
        );
    }

    // And it actually answers.
    let mut env = json!(null);
    for _ in 0..100 {
        env = client.tool(
            "find",
            json!({ "query": "where do we handle an inbound request", "target": "semantic" }),
        );
        if env["data"]["matches"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // "handle" and "request" are both in the fixture, so the lexical leg
    // contributes and the fused route answers.
    assert_eq!(env["data"]["route"]["tier"], "hybrid", "{env}");
}

#[test]
fn semantic_target_answers_natively_with_score() {
    // Gated on a locally-provisioned arctic-embed-xs dir (CI has no model, so it
    // skips). Proves the native path end to end. Uses its own tiny fixture so the
    // background warm embeds only a few chunks.
    let Ok(model_dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
        eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "api/handler.rs",
        "fn handle_request(req: Request) -> Response {\n    route(req)\n}\n",
    );
    write(
        "auth/password.rs",
        "fn hash_password(pw: &str) -> Hash {\n    argon2(pw)\n}\n",
    );
    write("db/config.rs", "struct Config {\n    timeout: u32,\n}\n");
    // Enable the tier via config before spawn — a tool call never provisions the
    // model; it is placed out of band (adr-006).
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let model_path = model_dir.replace('\\', "/");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("[semantic]\nenabled = true\nmodel-path = \"{model_path}\"\n"),
    )
    .unwrap();

    let mut client = McpClient::spawn_with_semantic(root);

    // Bring-up is asynchronous (it may have to download a model), so the tier
    // reports why it is not ready yet and flips to available when it is. That
    // transition is the contract a client relies on to tell "not yet" from
    // "broken", so assert both halves of it.
    let first = client.tool("server_status", json!({}));
    let first_semantic = &first["data"]["tiers"]["semantic"];
    if first_semantic["available"] != json!(true) {
        let reason = first_semantic["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("loading")
                || reason.contains("downloading")
                || reason.contains("building"),
            "a not-yet-ready tier names the step it is on, not a failure: {first}"
        );
    }
    wait_for_semantic_ready(&mut client);

    // The warmer embeds in the background; poll until the query returns.
    let mut env = json!(null);
    for _ in 0..100 {
        env = client.tool(
            "find",
            json!({ "query": "where do we handle an inbound request", "target": "semantic" }),
        );
        let has_hits = env["data"]["matches"]
            .as_array()
            .is_some_and(|m| !m.is_empty());
        if has_hits {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    assert_eq!(env["success"], true, "{env}");
    assert_eq!(env["data"]["route"]["target"], "semantic");
    assert_eq!(
        env["data"]["route"]["tier"], "hybrid",
        "the query shares handle/request with the fixture, so both legs answered: {env}"
    );
    assert_eq!(
        env["data"]["exhaustive"], false,
        "semantic is ranked, never exhaustive"
    );
    assert!(env["meta"]["degraded"].is_null(), "not degraded: {env}");
    let matches = env["data"]["matches"].as_array().unwrap();
    assert!(!matches.is_empty(), "found semantic matches: {env}");
    assert_eq!(
        matches[0]["path"], "api/handler.rs",
        "the request handler is the closest match: {env}"
    );
    assert!(
        matches[0]["score"].is_number(),
        "semantic matches carry a score"
    );
    assert!(matches[0]["line"].is_number());

    // The dense-only route, which the query above cannot reach. Nothing here
    // shares a term with any chunk — the fixture says handle/request,
    // hash/password/argon2, config/timeout — so BM25 returns nothing and the
    // route must say `semantic` rather than claim a leg that contributed
    // nothing. Without this, no test covers the unfused path at all.
    let dense_only = client.tool(
        "find",
        json!({ "query": "what protects stored secrets", "target": "semantic" }),
    );
    assert_eq!(
        dense_only["data"]["route"]["tier"], "semantic",
        "no shared term, so only the embeddings answered: {dense_only}"
    );
    assert!(
        !dense_only["data"]["matches"].as_array().unwrap().is_empty(),
        "and it still answers: {dense_only}"
    );
}

/// Poll `server_status` until the semantic tier reports available, or panic after
/// a bound with the last status. Shared by the semantic tests that otherwise each
/// re-derive the same wait loop.
fn wait_for_semantic_ready(client: &mut McpClient) {
    for _ in 0..100 {
        let status = client.tool("server_status", json!({}));
        if status["data"]["tiers"]["semantic"]["available"] == json!(true) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = client.tool("server_status", json!({}));
    panic!("the semantic tier never became ready within the bound: {status}");
}

#[test]
fn closing_stdin_shuts_down_an_idle_server() {
    // N2's leak diagnosis, first half. The roadmap could show surviving
    // `scout.exe` but not whether the server ignores a stdin EOF or never
    // receives one — opposite defects with opposite owners. This settles it: the
    // shutdown path (`main.rs` awaits `waiting()`, which returns on EOF, then
    // stops the warmer and flushes telemetry) actually terminates the process.
    // So a resident-process leak is not scout holding on past a delivered EOF; it
    // is an EOF that never arrives, which points at the client or the pipe owner.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // Answer once first, so the exit below is a shutdown and not a server that
    // never started.
    let env = client.tool(
        "find",
        json!({ "query": "cihidden_marker", "target": "content", "match": "literal" }),
    );
    assert_eq!(
        env["success"], true,
        "the server answers before we close it"
    );

    client.close_request_pipe();
    let bound = read_timeout();
    let status = client.wait_for_exit(bound).unwrap_or_else(|| {
        panic!(
            "the idle server did not exit within {bound:?} of a stdin EOF.\n{}",
            client.diagnostics()
        )
    });
    assert!(
        status.success(),
        "a clean disconnect is a clean exit, not a failure ({status})"
    );
}

#[test]
fn process_idle_timeout_exits_with_the_input_pipe_still_open() {
    let fx = fixture();
    let mut client = McpClient::launch(fx.path(), &["--idle-timeout-secs", "1"]);
    assert!(client.stdin.is_some());
    let status = client
        .wait_for_exit(read_timeout())
        .unwrap_or_else(|| panic!("{}", client.diagnostics()));
    assert!(status.success(), "{status}");
}

#[test]
fn client_pings_reset_process_idle_timeout_after_unload() {
    let fx = fixture();
    let mut client = McpClient::launch(fx.path(), &["--idle-timeout-secs", "2"]);
    client.tool("unload", json!({}));
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(500));
        client.request("ping", json!({}));
        assert!(client.child.try_wait().unwrap().is_none());
    }
    assert!(client.wait_for_exit(read_timeout()).unwrap().success());
}

#[test]
fn default_process_lifetime_has_no_idle_timeout() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(client.tool("server_status", json!({}))["success"], true);
    client.close_request_pipe();
    assert!(client.wait_for_exit(read_timeout()).unwrap().success());
}

#[test]
fn closing_stdin_shuts_down_a_server_mid_build() {
    // The idle case leaves one gap: a server is likeliest to hang on shutdown
    // while a background build still holds a thread. The warmer detaches a stuck
    // worker after a bounded wait, so even mid-build a stdin EOF must terminate
    // the process. Gated on a locally-provisioned model dir (CI has none, so it
    // skips) — the tier has to be genuinely warming for this to prove anything.
    let Ok(model_dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
        eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Enough files that the warmer still has chunks to embed when we cut it off.
    for i in 0..40 {
        std::fs::write(
            root.join(format!("src_{i}.rs")),
            format!("fn handle_request_{i}(req: Request) -> Response {{\n    route(req)\n}}\n"),
        )
        .unwrap();
    }
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let model_path = model_dir.replace('\\', "/");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("[semantic]\nenabled = true\nmodel-path = \"{model_path}\"\n"),
    )
    .unwrap();

    let mut client = McpClient::spawn_with_semantic(root);
    // The mid-build claim holds only if a warmer thread is actually loading the
    // model or embedding when we close. server_status exposes the sub-phase only
    // in the free-text `reason` — the structured `inline_state` collapses every
    // bring-up phase, the pre-start `Provisioning` ("downloading…") state
    // included, into `building` (state.rs), so it cannot discriminate. Match the
    // two worker reasons exactly (`Loading`, `Warming`) and never `Provisioning`.
    // Poll fast, because a warm-cache model load can pass in a few hundred ms.
    let worker_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut phase = "provisioning (no worker phase observed)";
    let mut last_reason = String::new();
    while std::time::Instant::now() < worker_deadline {
        let status = client.tool("server_status", json!({}));
        let semantic = &status["data"]["tiers"]["semantic"];
        if semantic["available"] == json!(true) {
            // Fast machine: the tiny build finished before we caught a worker
            // phase. Not a defect — close on the complete index; the dedicated
            // complete-index test covers that state deterministically.
            phase = "ready before a worker phase was observed";
            break;
        }
        last_reason = semantic["reason"].as_str().unwrap_or_default().to_string();
        if last_reason.starts_with("loading the embedding model")
            || last_reason.starts_with("building the semantic index")
        {
            phase = "worker (loading or building)";
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    // Print what we actually caught, so a reader sees the phase rather than
    // inferring it from a green tick.
    eprintln!(
        "mid-build shutdown: closing stdin at phase = {phase:?} (last reason {last_reason:?})"
    );

    client.close_request_pipe();
    let bound = read_timeout();
    // The load-bearing claim is bounded termination; a detached worker may make
    // the exit code non-zero, so assert that it exited, not how.
    client.wait_for_exit(bound).unwrap_or_else(|| {
        panic!(
            "the server did not exit within {bound:?} of a stdin EOF while building.\n{}",
            client.diagnostics()
        )
    });
}

#[test]
fn closing_stdin_shuts_down_a_server_with_a_complete_index() {
    // The exact N2 leaked state: an idle server holding a *complete* semantic
    // index and its resident warmer thread (the original processes were idle with
    // full indexes, not mid-build). Enable semantic, wait for the tier to be
    // ready, then close. This goes through the clean shutdown path — the warmer
    // stops without a detach — so a clean disconnect is exit 0, like the
    // no-semantic idle case. Gated on a local model dir; CI has none, so it skips.
    let Ok(model_dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
        eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("handler.rs"),
        "fn handle_request(req: Request) -> Response {\n    route(req)\n}\n",
    )
    .unwrap();
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let model_path = model_dir.replace('\\', "/");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("[semantic]\nenabled = true\nmodel-path = \"{model_path}\"\n"),
    )
    .unwrap();

    let mut client = McpClient::spawn_with_semantic(root);
    wait_for_semantic_ready(&mut client);

    client.close_request_pipe();
    let bound = read_timeout();
    let status = client.wait_for_exit(bound).unwrap_or_else(|| {
        panic!(
            "a server holding a complete index did not exit within {bound:?} of a stdin EOF.\n{}",
            client.diagnostics()
        )
    });
    assert!(
        status.success(),
        "a complete-index shutdown takes the clean path, so a clean disconnect is exit 0 ({status})"
    );
}

#[test]
fn hidden_files_searchable_by_default() {
    // W1: a token that exists only in a hidden (non-gitignored) file is found,
    // exhaustively, at its real path — the walker's ground truth includes it.
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let env = client.tool(
        "find",
        json!({"query": "cihidden_marker", "target": "content", "match": "literal"}),
    );
    assert_eq!(env["success"], true);
    assert_eq!(env["data"]["exhaustive"], true);
    let matches = env["data"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "found only in the hidden ci workflow");
    assert_eq!(
        matches[0]["path"].as_str().unwrap(),
        ".github/workflows/ci.yml"
    );
}

#[test]
fn ignored_worktrees_support_automatic_startup_and_explicit_recovery() {
    for relative in [".worktrees/task space", ".claude/worktrees/task"] {
        let fx = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(fx.path())
                .output()
                .expect("git runs");
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        std::fs::write(
            fx.path().join(".gitignore"),
            "/.worktrees/\n/.claude/\n/ignored.rs\n",
        )
        .unwrap();
        std::fs::write(fx.path().join("base.rs"), "fn base_marker() {}\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Scout Test",
            "-c",
            "user.email=scout@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "test(scout): prepare worktree",
        ]);
        git(&["worktree", "add", "--detach", relative, "HEAD"]);
        let checkout = fx.path().join(relative);
        std::fs::write(checkout.join("unique.rs"), "fn linked_marker_516() {}\n").unwrap();
        std::fs::write(checkout.join("ignored.rs"), "fn ignored_marker_516() {}\n").unwrap();
        git(&["worktree", "add", "--detach", "visible", "HEAD"]);
        std::fs::write(
            fx.path().join("visible/unique.rs"),
            "fn visible_marker_516() {}\n",
        )
        .unwrap();

        let query = json!({"query":"linked_marker_516", "target":"content", "match":"literal"});
        let mut parent = McpClient::spawn(fx.path());
        for full in [false, true] {
            for prefix in [None, Some(relative)] {
                let mut args = query.clone();
                if let Some(prefix) = prefix {
                    args["scope"] = json!({"pathPrefix":prefix});
                }
                let response = if full {
                    parent.tool("find", args)
                } else {
                    parent.tool_default("find", args)
                };
                let data = if full { &response["data"] } else { &response };
                assert_eq!(data["matches"], json!([]), "{response}");
                assert_eq!(data[if full { "exhaustive" } else { "complete" }], true);
                assert!(
                    data["hints"].as_array().unwrap().iter().any(|h| h
                        .as_str()
                        .unwrap()
                        .contains("linked worktrees under ignored paths")),
                    "{response}"
                );
                let root = if full {
                    &data["scope"]["root"]
                } else {
                    &data["root"]
                };
                assert_eq!(
                    root,
                    &parent.tool_default("server_status", json!({}))["root"]
                );
            }
        }
        let visible = parent.tool_default(
            "find",
            json!({"query":"visible_marker_516", "target":"content", "match":"literal"}),
        );
        assert_eq!(visible["matches"][0]["path"], "visible/unique.rs");
        assert!(visible.get("hints").is_none());

        // A new process discovers the linked checkout without --root or load.
        let mut automatic = McpClient::launch_from(&checkout, &["--no-semantic"], false);
        assert_eq!(
            automatic.tool_default("find", query.clone())["matches"][0]["path"],
            "unique.rs"
        );
        drop(automatic);

        let loaded = parent.tool("load", json!({"root":checkout, "semantic":false}));
        assert_eq!(loaded["success"], true, "{loaded}");
        assert_eq!(
            parent.tool_default("find", query)["matches"][0]["path"],
            "unique.rs"
        );
        let ignored = parent.tool_default(
            "find",
            json!({"query":"ignored_marker_516", "target":"content", "match":"literal"}),
        );
        assert_eq!(ignored["matches"], json!([]));
    }
}

#[test]
fn scope_advice_requires_a_complete_initial_miss() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    for (target, mode, query) in [
        ("content", "literal", "missing_marker_516"),
        ("content", "regex", "missing_marker_516"),
        ("content", "word", "missing_marker_516"),
        ("symbols", "literal", "missing_marker_516"),
        ("structural", "literal", "fn missing_marker_516() {}"),
    ] {
        for full in [false, true] {
            let args = json!({"query":query, "target":target, "match":mode, "scope":{"globs":["**/*.rs"]}});
            let response = if full {
                client.tool("find", args)
            } else {
                client.tool_default("find", args)
            };
            let data = if full { &response["data"] } else { &response };
            assert!(
                data["hints"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|h| h.as_str().unwrap().contains("Use load only")),
                "{response}"
            );
        }
    }
    for args in [
        json!({"query":"missing_marker_516", "target":"content", "match":"literal", "skip":1}),
        json!({"query":"missing_marker_516", "target":"content", "match":"fuzzy"}),
    ] {
        let result = client.tool_default("find", args);
        assert!(!result.to_string().contains("Use load only"), "{result}");
    }
}

#[test]
fn self_exclusion_keeps_git_status_clean() {
    let fx = fixture();
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(fx.path())
            .output()
            .expect("git runs")
    };
    let init = git(&["init", "-q"]);
    if !init.status.success() {
        eprintln!("skipping: git init failed");
        return;
    }
    git(&["add", "-A"]);

    let mut client = McpClient::spawn(fx.path());
    let env = client.tool("find", json!({ "query": "needle", "target": "content" }));
    assert_eq!(env["success"], true);

    // Invariant 1: scout's state writes never dirty the worktree.
    let status = git(&["status", "--porcelain"]);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        !text.contains(".glider"),
        "scout state must be excluded from git status, got:\n{text}"
    );
    let exclude = std::fs::read_to_string(fx.path().join(".git").join("info").join("exclude"))
        .unwrap_or_default();
    assert!(
        exclude.lines().any(|l| l.trim() == ".glider/"),
        "exclude entry written"
    );
}

#[test]
fn rg_parity_for_strict_queries() {
    // Invariant 3: strict results match ripgrep over the same scope.
    let rg = Command::new("rg").arg("--version").output();
    if rg.is_err() {
        eprintln!("skipping: ripgrep not installed");
        return;
    }
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());

    let battery: &[(&str, Value, Vec<&str>)] = &[
        (
            "needle",
            json!({"query": "needle", "target": "content", "match": "literal"}),
            vec![],
        ),
        (
            "id=\\d+",
            json!({"query": "/id=\\d+/", "target": "content"}),
            vec![],
        ),
        (
            "needle",
            json!({"query": "needle", "target": "content", "match": "word"}),
            vec!["-w"],
        ),
        (
            "NEEDLE",
            json!({"query": "NEEDLE", "target": "content", "case": "insensitive"}),
            vec!["-i"],
        ),
    ];
    for (pattern, args, rg_flags) in battery {
        let env = client.tool("find", args.clone());
        assert_eq!(env["success"], true, "{args}");
        assert_eq!(env["data"]["exhaustive"], true);
        let mut ours: Vec<(String, u64)> = env["data"]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["path"].as_str().unwrap().to_string(),
                    m["line"].as_u64().unwrap(),
                )
            })
            .collect();
        ours.sort();
        ours.dedup(); // multiple matches on one line → one rg line

        let mut cmd = Command::new("rg");
        // --hidden matches scout's default hidden-file indexing; the glob
        // excludes match scout's always-excluded .git/.glider (so the scopes
        // are identical for the parity comparison).
        cmd.args([
            "--line-number",
            "--no-heading",
            "--path-separator",
            "/",
            "--hidden",
            // The fixture holds a .gitignore and no .git. rg requires a git
            // repository before it honours a .gitignore, so without this flag it
            // reads none of them and reports `app.log` and `target/out.txt`,
            // which scout correctly excludes. The mismatch is rg's scope, not a
            // parity failure. Verified on ripgrep 15.1.0.
            "--no-require-git",
            "--glob",
            "!.git/",
            "--glob",
            "!.glider/",
        ]);
        for f in rg_flags {
            cmd.arg(f);
        }
        cmd.arg("--").arg(pattern).current_dir(fx.path());
        let out = cmd.output().expect("rg runs");
        let mut theirs: Vec<(String, u64)> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut parts = l.splitn(3, ':');
                let path = parts.next()?.to_string();
                let line = parts.next()?.parse().ok()?;
                Some((path, line))
            })
            .collect();
        theirs.sort();
        theirs.dedup();

        assert_eq!(ours, theirs, "rg parity for {pattern}");
    }
}

// ---------------------------------------------------------------------------
// Scale, budget, and concurrency.
//
// The genres from the test fixture policy that the fixture above
// structurally cannot cover. `fixture()` is eleven files with a root-only
// `.gitignore` and one server per test, so a budget can never bind, a nested
// ignore rule never occurs, and no two writers ever meet. Every defect found in
// the 2026-07-27 session lived in exactly that gap.
// ---------------------------------------------------------------------------

/// A workspace big enough for the find budget to matter, carrying the shapes a
/// real repository has. Deterministic and offline: a generator beats a committed
/// corpus at scale, and beats a real checkout in per-PR CI.
fn generated_corpus(files: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    std::fs::create_dir_all(root.join(".git")).unwrap();
    write(".gitignore", "*.log\n");
    // Nested ignore file plus a populated ignored tree: the monorepo shape.
    write("pkg/rust/.gitignore", "target/\n");

    for i in 0..files {
        // Spread across directories so the sorted scope is not one flat listing.
        let bucket = i % 64;
        // Matches are deliberately *sparse*, so the budget is what binds and the
        // corpus stays cheap to build. (This also used to avoid tripping the
        // strict match cap first, which no longer exists.)
        let body = if i % 4 == 0 {
            format!("pub fn f{i}() {{\n    // corpusneedle {i}\n}}\n")
        } else {
            format!("pub fn f{i}() {{\n    let x = {i};\n}}\n")
        };
        write(&format!("pkg/rust/src/d{bucket}/m{i}.rs"), &body);
        if i % 8 == 0 {
            // Ignored by the nested rule — never in scope, never a match.
            write(
                &format!("pkg/rust/target/debug/a{i}.rlib"),
                "corpusneedle in ignored build output\n",
            );
        }
    }
    write("pnpm-lock.yaml", "lockfileVersion: '9.0'\npackages:\n");
    dir
}

#[test]
fn a_strict_scan_covers_a_large_workspace_without_a_false_zero() {
    // The issues.md #2 shape, as a test: a scan that runs out of budget after a
    // fraction of the scope and answers `total: 0` for code that is present. The
    // assertion is on *coverage*, not milliseconds — a wall-clock bound tight
    // enough to be meaningful is too tight for a shared runner.
    //
    // What this guards, honestly: the completeness **contract** — that a
    // truncated scan can never present itself as an empty one, and that a
    // complete scan accounts for every in-scope file. What it does **not**
    // guard is the parallelism itself. That was measured: with the scan forced
    // single-threaded this test still passes, because 12k generated files of
    // ~40 bytes are trivial work next to the 47,657-file, 15.3 GB repository
    // where the defect appeared. Sizing the corpus up until it discriminates
    // would trade a 20 s test for a multi-minute one on every PR. The
    // throughput regression belongs in the nightly, against a real repository;
    // this belongs here, because the contract is what silently broke.
    //
    // The budget is raised here rather than left at its 20 s default. That
    // default is sized for an interactive query on a developer's machine, and a
    // loaded self-hosted runner has stopped this scan after 1564 of the 12003
    // files — scout keeping its documented promise, and the test asking a
    // question about the machine instead of about the contract. Five minutes is
    // ~300x the healthy time and ~5x the slowest rate yet observed on CI, so
    // full coverage is what actually runs, here and on any runner short of a
    // dead one.
    //
    // Two clocks have to stay ordered for that to hold: client read timeout >
    // find budget > any real scan. The harness default is 30 s local and 120 s
    // on the contended host, both *under* this budget — so a machine slow
    // enough to truncate would panic in `request` before the partial response
    // arrived, and the disclosure branch below could never run. The client is
    // given room to outwait the budget, and only this client: the field is
    // per-client precisely so one long test cannot shorten anybody else's.
    let fx = generated_corpus(12_000);
    let cfg_dir = fx.path().join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nfind-budget-ms = 300000\n",
    )
    .unwrap();
    let mut client = McpClient::spawn(fx.path());
    // `max`, not assignment: SCOUT_E2E_TIMEOUT_SECS is someone deliberately
    // widening the wait, and this must not narrow it back.
    client.timeout = client.timeout.max(Duration::from_secs(600));

    let response = client.tool(
        "find",
        json!({ "query": "corpusneedle", "target": "content", "match": "literal", "take": 5 }),
    );
    let data = &response["data"];
    let coverage = &data["coverage"];

    // The defect: a confident zero produced by not looking. Guard the shape
    // directly, so a regression cannot pass by returning an honest-looking empty.
    let total = data["paging"]["total"].as_u64().unwrap();
    let complete = coverage["complete"].as_bool().unwrap();
    if total == 0 && !complete {
        panic!(
            "a truncated scan reporting zero matches is the false-zero defect: \
             total={total} complete={complete} coverage={coverage}"
        );
    }

    if complete {
        assert_eq!(
            coverage["scannedFiles"], coverage["inScopeFiles"],
            "a complete scan scanned every in-scope file"
        );
        assert_eq!(
            total, 3_000,
            "one match per generated source file, and none from the ignored build tree"
        );
        assert_eq!(data["exhaustive"], json!(true));
    } else {
        // A machine that cannot read 12k files of ~40 bytes inside five minutes
        // is not one this test can hold to a match count — the count is checked
        // above, on every machine that finishes. What still binds on any machine
        // is the half the defect was about: a scan that stopped early says so,
        // names where coverage ended, and admits it left files unread.
        assert_eq!(data["exhaustive"], json!(false), "{response}");
        assert_eq!(response["meta"]["partial"], json!(true), "{response}");
        assert_eq!(
            coverage["inScopeFiles"].as_u64().unwrap(),
            12_003,
            "the scope is the whole workspace whether or not the scan finished it"
        );
        assert!(
            coverage["scannedFiles"].as_u64().unwrap() < 12_003,
            "a partial scan cannot have scanned every in-scope file: {coverage}"
        );
        assert!(
            coverage["stoppedAt"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "a partial scan names the file coverage ended at: {coverage}"
        );
    }
}

#[test]
fn an_ignored_build_tree_contributes_nothing_at_scale() {
    // The runaway's other half, from the outside: paths under a *nested* ignore
    // rule must not reach the index at all. The unit-level invariant test in
    // scout-core pins the filter; this pins the observable consequence.
    let fx = generated_corpus(500);
    let mut client = McpClient::spawn(fx.path());
    let status = client.tool("server_status", json!({}));
    let indexed = status["data"]["indexedFiles"].as_u64().unwrap();

    // 500 sources + the root .gitignore + the nested one + the lockfile.
    assert_eq!(
        indexed, 503,
        "only non-ignored files are indexed; the target/ tree must be absent"
    );
}

#[test]
fn two_servers_on_one_workspace_leave_a_loadable_store() {
    // Every other test runs exactly one server, which is why a shared temp file
    // could corrupt `store.bin` unnoticed. Nothing here needs the semantic tier
    // to be *available* — the point is that two processes sharing one workspace
    // directory do not damage each other's state.
    let fx = generated_corpus(200);
    let mut a = McpClient::spawn(fx.path());
    let mut b = McpClient::spawn(fx.path());

    for _ in 0..3 {
        let ra = a.tool(
            "find",
            json!({ "query": "corpusneedle", "target": "content", "match": "literal", "take": 2 }),
        );
        let rb = b.tool(
            "find",
            json!({ "query": "corpusneedle", "target": "content", "match": "literal", "take": 2 }),
        );
        assert_eq!(ra["success"], json!(true));
        assert_eq!(rb["success"], json!(true));
        assert_eq!(
            ra["data"]["paging"]["total"], rb["data"]["paging"]["total"],
            "two servers over one workspace agree about what is there"
        );
    }

    // No writer may leave a temp file behind for another to trip over.
    let vectors = fx.path().join(".glider").join("scout").join("vectors");
    if vectors.is_dir() {
        let residue: Vec<String> = std::fs::read_dir(&vectors)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(residue.is_empty(), "temp residue left behind: {residue:?}");
    }
}

// ---------------------------------------------------------------------------
// Continuation tokens, on the wire.
//
// The unit tests in continuation.rs prove the token round-trips and refuses
// what it should. They cannot see which tier issued one, or whether a resume
// makes progress — and a tier gate that existed only in a doc comment passed
// them all while shipping nothing.
// ---------------------------------------------------------------------------

/// Only the lexical strict scans check their deadline before reading a file, so
/// only their budget stop names a file nobody started.
///
/// The structural and symbols tiers re-check after parsing and walking a file,
/// because one large file can exhaust the budget alone. Their `stoppedAt` is a
/// fully-searched file, so a resume beginning there would hand a caller that
/// file's matches twice.
#[test]
fn only_a_tier_that_can_resume_exactly_offers_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.rs", "b.rs", "c.rs"] {
        std::fs::write(root.join(name), "fn handle() {\n    let needle = 1;\n}\n").unwrap();
    }
    write_budget_stopper(root, "a.rs");
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nfind-budget-ms = 1\n",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);

    // Strict content: the stop names the first unread file, so it resumes.
    let strict = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "match": "literal" }),
    );
    assert_eq!(strict["data"]["exhaustive"], false, "{strict}");
    assert!(
        strict["data"]["continuationToken"].is_string(),
        "a strict budget stop must offer a resume: {strict}"
    );

    // Structural and symbols: the stop names a file already searched.
    for target in ["structural", "symbols"] {
        let query = if target == "structural" {
            "fn $NAME() { $$$ }"
        } else {
            "handle"
        };
        let env = client.tool("find", json!({ "query": query, "target": target }));
        assert_eq!(env["success"], true, "{env}");
        assert!(
            env["data"]["continuationToken"].is_null(),
            "{target} must not offer a token it cannot resume from exactly: {env}"
        );
    }
}

/// A resume that finishes nothing must not hand back the same token again.
///
/// When the file a resume starts at cannot be searched inside the budget, the
/// scan stops at that same file having scanned none. Re-encoding that stop
/// returns the token the caller just used, so a client following the
/// accumulate-the-legs guidance loops on one file forever without ever seeing
/// that it is stuck.
#[test]
fn a_resume_that_makes_no_progress_is_not_offered_another_token() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(root.join(name), "needle here\n").unwrap();
    }
    write_budget_stopper(root, "a.txt");
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    // The first file exceeds the budget on every leg.
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nfind-budget-ms = 1\n",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);

    // The watcher is live and scout writes its own state under .glider/scout/,
    // so a batch can land between the two legs and refuse the token on its
    // merits. That refusal is correct - it is just not the case under test - so
    // retry until a pair of legs runs with the index holding still. Waiting for
    // quiet instead would be a guess at a duration; this waits for the thing
    // actually needed.
    let mut second;
    let mut moved = 0;
    loop {
        let first = client.tool(
            "find",
            json!({ "query": "needle", "target": "content", "match": "literal" }),
        );
        let token = first["data"]["continuationToken"]
            .as_str()
            .unwrap_or_else(|| panic!("first leg offers a token: {first}"))
            .to_string();

        second = client.tool(
            "find",
            json!({
                "query": "needle", "target": "content", "match": "literal",
                "continuationToken": token
            }),
        );
        if second["success"] == true {
            break;
        }
        moved += 1;
        assert!(moved < 10, "the index never held still: {second}");
    }
    assert_eq!(second["data"]["coverage"]["scannedFiles"], 0);
    assert!(!second.to_string().contains("Use load only"));
    assert!(
        second["data"]["continuationToken"].is_null(),
        "a leg that finished nothing must not reissue the token: {second}"
    );

    let hint = second["data"]["hints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|h| h.contains("NO RESUME OFFERED"))
        .unwrap_or_else(|| panic!("says why it stopped offering: {second}"));
    assert!(
        hint.contains("find-budget-ms") || hint.contains("Narrow the scope"),
        "and names a way out: {hint}"
    );
}

/// A token must be refused when it does not describe this exact call.
#[test]
fn a_token_from_another_search_is_refused_on_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(root.join(name), "needle here\n").unwrap();
    }
    write_budget_stopper(root, "a.txt");
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nfind-budget-ms = 1\n",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);
    let first = client.tool(
        "find",
        json!({ "query": "needle", "target": "content", "match": "literal" }),
    );
    let token = first["data"]["continuationToken"]
        .as_str()
        .unwrap_or_else(|| panic!("first leg offers a token: {first}"))
        .to_string();

    // A different query with the same token: refused, not served.
    let other = client.tool(
        "find",
        json!({
            "query": "haystack", "target": "content", "match": "literal",
            "continuationToken": token.clone()
        }),
    );
    assert_eq!(other["success"], false, "{other}");
    assert!(
        other["error"]
            .as_str()
            .unwrap_or_default()
            .contains("continuationToken"),
        "the error names the token: {other}"
    );

    // Tampering with the resume path is refused too - the digest covers it.
    let moved = format!("{token}zzz");
    let edited = client.tool(
        "find",
        json!({
            "query": "needle", "target": "content", "match": "literal",
            "continuationToken": moved
        }),
    );
    assert_eq!(
        edited["success"], false,
        "an edited token is refused: {edited}"
    );

    // And skip alongside a token is refused rather than double-applied.
    let with_skip = client.tool(
        "find",
        json!({
            "query": "needle", "target": "content", "match": "literal",
            "continuationToken": token, "skip": 5
        }),
    );
    assert_eq!(with_skip["success"], false, "{with_skip}");
    assert!(
        with_skip["error"]
            .as_str()
            .unwrap_or_default()
            .contains("skip"),
        "and says why: {with_skip}"
    );
}

/// A leg that used `skip` cannot hand out a token.
///
/// The guard refuses a token *with* skip, so a resumed call must drop it - and a
/// first leg that stopped before consuming its skip has nowhere to record the
/// remainder. The resume would then return the first match of the next stretch
/// rather than the nth the caller asked for.
#[test]
fn a_leg_that_used_skip_is_not_offered_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(
            root.join(name),
            "needle here
",
        )
        .unwrap();
    }
    write_budget_stopper(root, "a.txt");
    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]
find-budget-ms = 1
",
    )
    .unwrap();

    let mut client = McpClient::spawn(root);
    let env = client.tool(
        "find",
        json!({
            "query": "needle", "target": "content", "match": "literal", "skip": 2
        }),
    );

    assert_eq!(env["success"], true, "{env}");
    assert!(
        env["data"]["continuationToken"].is_null(),
        "a leg with skip must not offer a resume it cannot honour: {env}"
    );
    let hint = env["data"]["hints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|h| h.contains("NO RESUME OFFERED"))
        .unwrap_or_else(|| panic!("says why: {env}"));
    assert!(hint.contains("skip"), "and names skip: {hint}");
}

/// An acronym's own file must win even when it lands on a later fuzzy page.
///
/// fff pages in its own score order and the initialism bonus is added
/// afterwards, so the page that holds the right answer can be the second one.
/// Paging stopped as soon as `take` hits were collected, then sorted a set the
/// winner was never in — the re-rank looked correct in unit tests and did
/// nothing on the wire. `fuzzy-pool` is set to 1 so two files reproduce what
/// needs a thousand at the default.
#[test]
fn an_acronym_outranks_a_scattered_match_on_a_later_page() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    // Both match "LRS" as a subsequence; only the second is named by it.
    std::fs::write(src.join("ShowMoreLabelRendererSettings.cs"), "class A {}\n").unwrap();
    std::fs::write(src.join("LedgerRecordStoreService.cs"), "class B {}\n").unwrap();

    let cfg_dir = root.join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(cfg_dir.join("config.toml"), "[limits]\nfuzzy-pool = 1\n").unwrap();

    let mut client = McpClient::spawn(root);
    let env = client.tool(
        "find",
        json!({
            "query": "LRS",
            "match": "fuzzy",
            "target": "files",
            "take": 1,
            "scope": { "pathPrefix": "src" }
        }),
    );

    assert_eq!(env["success"], true, "{env}");
    let first = env["data"]["matches"][0]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("no matches: {env}"));
    assert!(
        first.contains("LedgerRecordStoreService"),
        "the subsystem LRS names must come first, got {first}"
    );
}

/// One file must not be able to consume the whole scan budget with nothing to
/// show for it.
///
/// A file reaches a grammar by its **extension** — `language_of` is a pure
/// extension match — so a `.rs` holding something that is not Rust gets parsed
/// as Rust, and tree-sitter's error recovery is superlinear: the shared
/// fixture's 1.3 MB `generated/big_file.rs` once measured ~12 minutes. The caps
/// around the parse could not see it, because `deadline` was checked *between*
/// files and `parse_cap` counts files, so `find` for a token that happens to
/// appear in such a file simply never returned.
///
/// `auto` is covered too: an identifier-shaped query routes there by itself, so
/// a bare `find {"query": "needle"}` hit the same wall.
///
/// The property is that the cut lands *inside* the parse, so what the test
/// needs is a parse that outlasts the budget — not any particular wall-clock
/// cost. Newer tree-sitter recovers from garbage far faster than the ~12 min of
/// old (the shared fixture now parses in a few seconds), fast enough that the
/// shared file no longer overruns a generous budget on a quick CI runner. So
/// this test grows its *own* copy of the pathological file well past anything a
/// machine can parse inside the pinned budget, and leaves the shared fixture —
/// and the 62 other tests that build it — small.
#[test]
fn one_pathological_file_cannot_consume_the_whole_budget() {
    let fx = fixture();
    // Overwrite the shared fixture's `big_file.rs` with a much larger one, local
    // to this test. The exact size is not the point; it only has to be big
    // enough that no machine finishes parsing it as (invalid) Rust within the
    // budget below, so the deadline always fires *mid-parse*. `fixture()` writes
    // 40k such lines; a quick CI runner chews through those in well under the
    // old 8 s budget, which is why this test grows it far past that.
    let mut big = String::with_capacity(4_000_000);
    for i in 0..250_000 {
        big.push_str(&format!("filler line {i}\n"));
    }
    big.push_str("the big needle\n");
    std::fs::write(fx.path().join("generated/big_file.rs"), &big).unwrap();
    // Pin the budget instead of riding the default: the property under test is
    // budget-relative (the cut reaches *inside* the parse), and the pinned
    // value must stay under the client's read timeout or the request panics
    // before the disclosure this test exists to assert on ever arrives. It is
    // kept small on purpose — the cut bounds the elapsed time, so a smaller
    // budget keeps the test quick while still landing inside the huge parse.
    let cfg_dir = fx.path().join(".glider").join("scout");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[limits]\nfind-budget-ms = 3000\n",
    )
    .unwrap();
    let mut client = McpClient::spawn(fx.path());

    for body in [
        json!({ "query": "needle", "target": "symbols" }),
        json!({ "query": "needle" }),
        json!({ "query": "needle", "target": "symbols", "scope": { "globs": ["**/*.rs"] } }),
    ] {
        let started = std::time::Instant::now();
        let env = client.tool("find", body.clone());
        let elapsed = started.elapsed();

        assert_eq!(env["success"], true, "{body}: {env}");
        // Comfortably inside the client's read timeout: the point is that the
        // budget now bounds the parse, not merely the file loop.
        assert!(
            elapsed < std::time::Duration::from_secs(25),
            "{body}: took {elapsed:?}"
        );
        // And it says so rather than reporting a complete result over a scope it
        // never finished — naming the file where coverage ended.
        assert_eq!(env["meta"]["partial"], true, "{body}: {env}");
        assert_eq!(
            env["data"]["coverage"]["stoppedAt"], "generated/big_file.rs",
            "{body}: the disclosure must name the file that ran out of budget"
        );
    }
}

// ---------------------------------------------------------------------------
// The timeout report.
//
// The flake is a property of the host and cannot be asserted on, so these pin
// the report instead: a timeout used to print one line at a line number and
// throw the server's stderr away, which cost a job-log read every time.

/// A live server that has not answered yet must be reported as slow, not dead.
#[test]
fn a_timeout_says_the_server_is_still_running() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let report = client.timeout_report("find", 7, Duration::from_secs(31));

    assert!(report.contains("no response to find (id 7)"), "{report}");
    assert!(report.contains("31s"), "the wait is quoted: {report}");
    assert!(
        report.contains("still runs, so it is too slow rather than dead"),
        "a live server must not read as a crash: {report}"
    );
    assert!(
        report.contains(TIMEOUT_ENV),
        "the report names the knob that raises the wait: {report}"
    );
    // A run of spaces mid-sentence is what a lost line continuation looks like,
    // and this report is read by a person under time pressure. The stderr tail
    // is exempt: those lines are indented on purpose, and are the server's.
    for line in report
        .lines()
        .take_while(|l| !l.starts_with("server stderr"))
    {
        assert!(
            !line.contains("  "),
            "the report leaked its source indentation: {line:?}"
        );
    }
}

/// A server that exited must be reported as exited, with whatever it said.
#[test]
fn a_timeout_says_when_the_server_has_died() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    client.child.kill().expect("kill the server");
    client.child.wait().expect("reap the server");

    let report = client.timeout_report("sync", 3, Duration::from_secs(2));
    assert!(
        report.contains("already exited"),
        "a dead server must not read as a slow one: {report}"
    );
    assert!(
        report.contains("not contention") && report.contains("A re-run will not help"),
        "the advice must follow the diagnosis: telling someone to re-run a crash \
         wastes a cycle and teaches them to re-run everything: {report}"
    );
    assert!(!report.contains("busy host"), "{report}");
    assert!(
        !report.contains(TIMEOUT_ENV),
        "raising the wait cannot fix a crash: {report}"
    );
    assert!(report.contains("stderr"), "{report}");
}

/// The wiring: a request that times out raises the report, not a bare `expect`.
#[test]
fn a_request_that_times_out_raises_the_report() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    // A zero wait alone would be a race: `recv_timeout` hands back an
    // already-queued message whatever the deadline, so a fast host answers
    // first. Reading from a channel nothing writes to cannot be won. The
    // sender is held so the wait runs out rather than disconnecting.
    let (_never_written, empty) = mpsc::channel::<String>();
    client.lines = empty;
    client.timeout = Duration::ZERO;

    // The panic hook is left alone: it is global, the harness runs tests
    // concurrently, and silencing it would swallow another test's diagnostics.
    // The report prints during a passing run, which is noise, not a failure.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.request("server_status", json!({}))
    }));

    let panic = outcome.expect_err("a zero wait must time out");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or("<not a string>");
    assert!(
        message.contains("no response to server_status"),
        "the panic must carry the report: {message}"
    );
    assert!(
        message.contains("still runs"),
        "the server was never touched, so the report must not call it dead: {message}"
    );
}

/// The contended host gets a longer wait, and any host can override it.
#[test]
fn the_wait_is_longer_on_the_contended_host() {
    assert!(
        READ_TIMEOUT_CONTENDED > READ_TIMEOUT_LOCAL,
        "a shared host needs more room than a developer machine"
    );
    // Keyed on the runner application, not on `CI`: the hosted macOS job sets
    // `CI` too, and gave itself a 120 s ceiling for contention it never had.
    assert!(contended(Some("self-hosted"), true));
    assert!(!contended(Some("github-hosted"), true));
    assert!(!contended(None, false));
    // An unset variable under CI keeps the long wait. That is the safe way to
    // be wrong: it costs a slow failing run instead of the flake coming back.
    assert!(contended(None, true));
    // The override is what a recurrence should reach for before the constant
    // is raised for everybody.
    assert_eq!(TIMEOUT_ENV, "SCOUT_E2E_TIMEOUT_SECS");
}

/// A server that dies before a request is written fails in `send`, not at the
/// read — and that path used to end at a bare `expect`, throwing away the
/// stderr that explains the crash.
#[test]
fn a_write_to_a_dead_server_reports_why() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    client.child.kill().expect("kill the server");
    client.child.wait().expect("reap the server");

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Enough traffic that the closed pipe is certainly noticed: the first
        // write after a kill can still land in the OS buffer.
        for _ in 0..64 {
            client.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
        }
    }));

    let panic = outcome.expect_err("writing to a dead server must fail");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or("<not a string>");
    assert!(
        message.contains("failed to send to the server"),
        "{message}"
    );
    assert!(
        message.contains("already exited"),
        "the write failure carries the same diagnosis as a timeout: {message}"
    );
}

/// The report quotes a bounded tail, however much the server wrote.
///
/// A server stuck in an error loop writes for the whole wait. Keeping every
/// line would exhaust the runner before producing the report that explains it,
/// so the buffer is capped — and the report caps again, so the guarantee holds
/// even if someone unbounds the buffer.
#[test]
fn the_stderr_tail_is_bounded() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    {
        let mut held = client.stderr.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..500 {
            held.push_back(format!("noise line {i}"));
        }
    }
    let report = client.timeout_report("find", 1, Duration::from_secs(1));
    let quoted = report
        .lines()
        .filter(|l| l.trim_start().starts_with("noise line "))
        .count();
    assert_eq!(
        quoted, STDERR_TAIL_LINES,
        "the report must quote a bounded tail, not everything the server wrote"
    );
    assert!(
        report.contains("noise line 499"),
        "and it must be the *last* lines, which are the ones that explain a crash"
    );
}

#[test]
fn compact_default_and_full_are_available_over_stdio() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let args = json!({"query":"needle", "target":"content", "match":"literal", "take":1});
    let compact = client.tool_default("find", args.clone());
    let full = client.tool("find", args.clone());
    assert_eq!(compact["root"], full["data"]["scope"]["root"]);
    assert_eq!(compact["complete"], true);
    assert_eq!(
        compact["matches"][0]["text"],
        full["data"]["matches"][0]["preview"]
    );
    assert!(compact.get("meta").is_none());
    assert!(compact.get("query").is_none());
    assert!(compact.get("route").is_none());
    assert!(compact.to_string().len() < full.to_string().len() / 2);
    if let Some(next) = compact.get("next") {
        let mut next_args = args.clone();
        next_args
            .as_object_mut()
            .unwrap()
            .extend(next.as_object().unwrap().clone());
        let page = client.tool_default("find", next_args);
        assert_ne!(page["matches"], compact["matches"]);
    }
    let empty = client.tool_default(
        "find",
        json!({"query":"does-not-exist-629", "target":"content", "match":"literal"}),
    );
    assert_eq!(empty["matches"], json!([]));
    assert_eq!(empty["complete"], true);
    assert_eq!(empty.as_object().unwrap().len(), 4);
    assert!(
        empty["hints"][0]
            .as_str()
            .unwrap()
            .contains("Use load only")
    );
    let auto = client.tool_default("find", json!({"query":"needle"}));
    assert!(auto["route"].is_object());
    let other = fixture();
    let loaded = client.tool_default(
        "load",
        json!({"root":other.path(),"acknowledge":true,"semantic":false}),
    );
    let repointed = client.tool_default("find", args);
    assert_eq!(repointed["root"], loaded["root"]);
    assert_ne!(repointed["root"], compact["root"]);
}

#[test]
fn format_validation_precedes_lifecycle_changes_and_guide_survives_unload() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let list = client.request("resources/list", json!({}));
    assert_eq!(list["resources"][0]["uri"], "scout://guide");
    let guide = client.request("resources/read", json!({"uri":"scout://guide"}));
    assert!(
        guide["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Full response reference")
    );
    for tool in [
        "load",
        "unload",
        "sync",
        "send_feedback",
        "find",
        "changed_symbols",
        "server_status",
    ] {
        let bad = client.tool_default(tool, json!({"responseDetail":"brief"}));
        assert_eq!(bad["success"], false);
        assert!(bad["error"].as_str().unwrap().contains("responseDetail"));
        assert_eq!(
            client.tool_default("server_status", json!({}))["loaded"],
            true
        );
    }
    let unloaded = client.tool_default("unload", json!({}));
    assert_eq!(unloaded["root"], Value::Null);
    assert_eq!(unloaded["loaded"], false);
    assert_eq!(unloaded["roots"], json!([]));
    assert!(unloaded["generation"].is_u64());
    assert!(unloaded["resourceLimits"].is_object());
    assert_eq!(
        client.request("resources/read", json!({"uri":"scout://guide"})),
        guide
    );
    let failure = client.tool_default("find", json!({"query":"needle"}));
    assert_eq!(failure["success"], false);
    assert!(failure["error"].as_str().unwrap().contains("load"));
}

#[test]
fn compact_strict_search_discloses_an_empty_scope() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    for mode in ["literal", "regex", "word"] {
        let result = client.tool_default(
            "find",
            json!({
                "query":"needle", "target":"content", "match":mode,
                "scope":{"pathPrefix":"directory-that-does-not-exist"}
            }),
        );
        assert_eq!(result["complete"], true);
        assert_eq!(result["matches"], json!([]));
        assert_eq!(
            result["coverage"],
            json!({"scannedFiles":0,"inScopeFiles":0})
        );
    }
}

#[test]
fn compact_offset_pages_expose_sync_and_reload_identity_changes() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let args = json!({"query":"needle", "target":"content", "match":"literal", "take":1});
    let first = client.tool_default("find", args.clone());
    assert!(first["next"]["skip"].is_u64());
    let mut next_args = args;
    next_args["skip"] = first["next"]["skip"].clone();
    next_args["take"] = json!(50);
    let last = client.tool_default("find", next_args.clone());
    assert!(last.get("next").is_none());
    assert_eq!(last["pageIdentity"], first["pageIdentity"]);
    let sync = client.tool_default("sync", json!({"full":true}));
    assert!(sync["indexRevision"].is_u64());
    let changed = client.tool_default("find", next_args.clone());
    assert_ne!(changed["pageIdentity"], first["pageIdentity"]);
    client.tool_default("load", json!({"root":fx.path(),"semantic":false}));
    let reloaded = client.tool_default("find", next_args);
    assert_ne!(reloaded["pageIdentity"], first["pageIdentity"]);
}

#[test]
fn compact_page_identity_tracks_content_edits_without_membership_changes() {
    let fx = fixture();
    let mut client = McpClient::spawn(fx.path());
    let args = json!({"query":"needle", "target":"content", "match":"literal", "take":1});
    let first = client.tool_default("find", args.clone());
    let before = client.tool("find", args.clone());
    std::fs::write(fx.path().join("cs/Program.cs"), "class Program {}\n").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let after = loop {
        let value = client.tool("find", args.clone());
        if value["meta"]["pageIdentity"] != before["meta"]["pageIdentity"] {
            break value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "watcher did not observe the content edit"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        after["meta"]["indexRevision"],
        before["meta"]["indexRevision"]
    );
    let page = client.tool_default("find", json!({"query":"needle","target":"content","match":"literal","skip":first["next"]["skip"],"take":50}));
    assert!(page["pageIdentity"].is_string());
    assert_ne!(page["pageIdentity"], first["pageIdentity"]);
}

#[test]
fn fuzzy_snapshots_keep_scoped_rankings_across_edits_and_page_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".glider/scout")).unwrap();
    std::fs::write(
        root.join(".glider/scout/config.toml"),
        "[limits]\nfuzzy-pool = 1\n",
    )
    .unwrap();
    for (name, body) in [
        ("a.rs", "fn needl_e() {}\n"),
        ("b.rs", "fn need_le() {}\n"),
        ("z.rs", "fn needle() {}\n"),
    ] {
        std::fs::write(root.join("src").join(name), body).unwrap();
    }
    let mut client = McpClient::spawn(root);
    let args = json!({"query":"needle", "target":"content", "match":"fuzzy", "scope":{"pathPrefix":"src"}, "take":1});
    let first = client.tool_default("find", args.clone());
    assert!(first["next"]["continuationToken"].is_string(), "{first}");
    assert!(first["next"].get("skip").is_none());
    let mut all_args = args.clone();
    all_args["take"] = json!(50);
    let all = client.tool_default("find", all_args);
    assert_eq!(first["matches"][0], all["matches"][0]);
    assert_eq!(all["matches"].as_array().unwrap().len(), 3, "{all}");
    let independent = client.tool_default("find", args.clone());
    assert_ne!(independent["pageIdentity"], first["pageIdentity"]);
    std::fs::remove_file(root.join("src/z.rs")).unwrap();
    std::fs::write(root.join("src/b.rs"), "fn changed() {}\n").unwrap();
    client.tool("sync", json!({"full":true}));
    let mut resume = args.clone();
    resume["continuationToken"] = first["next"]["continuationToken"].clone();
    resume["take"] = json!(50);
    let last = client.tool_default("find", resume.clone());
    assert!(last.get("next").is_none(), "{last}");
    assert_eq!(first["pageIdentity"], last["pageIdentity"]);
    let mut combined = first["matches"].as_array().unwrap().clone();
    combined.extend(last["matches"].as_array().unwrap().clone());
    assert_eq!(combined, *all["matches"].as_array().unwrap());
    // The same snapshot also preserves the full envelope for full-mode consumers.
    let full = client.tool("find", resume.clone());
    assert_eq!(full["success"], true);
    assert_eq!(
        full["data"]["matches"].as_array().unwrap().len(),
        last["matches"].as_array().unwrap().len()
    );
    assert_eq!(
        full["data"]["matches"][0]["preview"],
        last["matches"][0]["text"]
    );
    let mut wrong_scope = resume.clone();
    wrong_scope["scope"] = json!({"pathPrefix":"other"});
    assert_eq!(client.tool_default("find", wrong_scope)["success"], false);
    let mut with_skip = resume.clone();
    with_skip["skip"] = json!(1);
    assert_eq!(client.tool_default("find", with_skip)["success"], false);
    client.tool("load", json!({"root":root,"semantic":false}));
    let expired = client.tool_default("find", resume);
    assert_eq!(expired["success"], false);
    assert!(expired["error"].as_str().unwrap().contains("Restart"));
}

#[test]
fn fuzzy_file_and_identifier_pages_use_saved_rankings() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["needle-a.unknown", "needle-b.unknown", "needle-c.unknown"] {
        std::fs::write(dir.path().join(name), "needle\n").unwrap();
    }
    let mut client = McpClient::spawn(dir.path());
    for target in ["files", "symbols"] {
        let args = json!({"query":"needle", "target":target, "take":1});
        let first = client.tool_default("find", args.clone());
        assert!(first["next"]["continuationToken"].is_string(), "{first}");
        let mut more = args;
        more["continuationToken"] = first["next"]["continuationToken"].clone();
        more["take"] = json!(50);
        let last = client.tool_default("find", more);
        assert_eq!(first["pageIdentity"], last["pageIdentity"]);
        assert!(last.get("next").is_none(), "{last}");
        let count = 1 + last["matches"].as_array().unwrap().len();
        assert_eq!(
            count,
            if target == "files" { 3 } else { 6 },
            "{first} {last}"
        );
    }
}

#[test]
fn fuzzy_next_arguments_replace_a_nonzero_initial_skip() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["needle-a.unknown", "needle-b.unknown", "needle-c.unknown"] {
        std::fs::write(dir.path().join(name), "needle\n").unwrap();
    }
    let mut client = McpClient::spawn(dir.path());
    let mut args = json!({"query":"needle", "target":"files", "take":1, "skip":1});
    let first = client.tool_default("find", args.clone());
    args.as_object_mut()
        .unwrap()
        .extend(first["next"].as_object().unwrap().clone());
    assert_eq!(args["skip"], 0);
    let last = client.tool_default("find", args);
    assert_eq!(last["pageIdentity"], first["pageIdentity"]);
    assert_eq!(last["matches"].as_array().unwrap().len(), 1);
    assert!(last.get("next").is_none(), "{last}");
}

#[test]
fn multi_root_startup_lifecycle_and_owned_pagination() {
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("linked");
    std::fs::create_dir(&child).unwrap();
    std::fs::write(
        parent.path().join("main.rs"),
        "fn primary() {} // slice_marker\n",
    )
    .unwrap();
    std::fs::write(child.join("main.rs"), "fn linked() {} // slice_marker\n").unwrap();
    // A linked worktree uses a .git file, rather than a directory.
    std::fs::write(child.join(".git"), "gitdir: ../.git/worktrees/linked\n").unwrap();
    let mut client = McpClient::launch(
        parent.path(),
        &["--no-semantic", "--root", child.to_str().unwrap()],
    );
    client.initialize();
    let status = client.tool("server_status", json!({}));
    assert_eq!(status["data"]["root"], Value::Null);
    let roots = status["data"]["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 2);
    let parent_id = roots
        .iter()
        .find(|entry| {
            entry["root"]
                .as_str()
                .unwrap()
                .replace('\\', "/")
                .ends_with(parent.path().to_str().unwrap().replace('\\', "/").as_str())
        })
        .unwrap()["rootId"]
        .clone();
    let child_id = roots
        .iter()
        .find(|entry| entry["rootId"] != parent_id)
        .unwrap()["rootId"]
        .clone();
    let generation = status["data"]["generation"].clone();
    let page = |client: &mut McpClient, skip| {
        client.tool("find", json!({"query":"slice_marker","target":"content","match":"literal","take":1,"skip":skip}))
    };
    let first = page(&mut client, 0);
    let second = page(&mut client, 1);
    assert_eq!(first["data"]["paging"]["total"], 2, "{first}");
    assert_eq!(
        first["meta"]["pageIdentity"],
        second["meta"]["pageIdentity"]
    );
    assert_ne!(
        first["data"]["matches"][0]["rootId"],
        second["data"]["matches"][0]["rootId"]
    );
    let owned = |client: &mut McpClient| {
        client.tool("find", json!({"query":"slice_marker","target":"content","match":"literal","scope":{"rootIds":[parent_id]},"take":1}))
    };
    let before = owned(&mut client);
    assert_eq!(before["data"]["paging"]["total"], 1);
    std::fs::write(
        child.join("main.rs"),
        "fn changed_linked() {} // slice_marker\n",
    )
    .unwrap();
    assert_eq!(
        client.tool("sync", json!({"full":true,"rootIds":[child_id]}))["success"],
        true
    );
    assert_eq!(
        before["meta"]["pageIdentity"],
        owned(&mut client)["meta"]["pageIdentity"]
    );
    for args in [
        json!({"rootIds":[]}),
        json!({"rootIds":["missing"]}),
        json!({"rootIds":[parent_id,parent_id]}),
    ] {
        assert_eq!(client.tool("unload", args)["success"], false);
        assert_eq!(
            client.tool("server_status", json!({}))["data"]["generation"],
            generation
        );
    }
    let bad = client.tool("load", json!({"roots":[{"root":parent.path()},{"root":parent.path().join("missing")}],"acknowledge":true}));
    assert_eq!(bad["success"], false);
    let noop = client.tool(
        "load",
        json!({"mode":"add","roots":[{"root":parent.path()}]}),
    );
    assert_eq!(noop["success"], true, "{noop}");
    assert_eq!(
        client.tool("server_status", json!({}))["data"]["generation"],
        generation
    );
    assert_eq!(
        client.tool("unload", json!({"rootIds":[child_id]}))["success"],
        true
    );
    let single = client.tool(
        "find",
        json!({"query":"slice_marker","target":"content","match":"literal"}),
    );
    assert_eq!(
        single["data"]["paging"]["total"], 2,
        "removing the child returns its files to the parent: {single}"
    );
    assert_eq!(client.tool("unload", json!({}))["success"], true);
    assert_eq!(
        client.tool("server_status", json!({}))["data"]["roots"],
        json!([])
    );
    let reloaded = client.tool(
        "load",
        json!({"roots":[{"root":parent.path(),"semantic":false},{"root":child,"semantic":false}]}),
    );
    assert_eq!(reloaded["success"], true, "reload failed: {reloaded}");
    let compact = client.tool_default(
        "find",
        json!({"query":"slice_marker","target":"content","match":"literal"}),
    );
    assert_eq!(compact["complete"], true, "{compact}");
    assert_eq!(compact["roots"].as_array().unwrap().len(), 2);
    assert!(
        compact["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["rootId"].is_string())
    );
}

#[test]
fn multi_root_startup_rejects_later_invalid_config_before_activation() {
    let first = tempfile::tempdir().unwrap();
    let later = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(later.path().join(".glider/scout")).unwrap();
    std::fs::write(
        later.path().join(".glider/scout/config.toml"),
        "[limits]\nsync-budget-ms = \"invalid\"\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_scout"))
        .args(["--no-semantic", "--no-telemetry", "--root"])
        .arg(first.path())
        .arg("--root")
        .arg(later.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        !first.path().join(".glider/scout").exists(),
        "preflight must precede root stores and watcher setup"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("sync-budget-ms"));
}
