//! `scout` — universal read-only code-intelligence MCP server (stdio).

#[cfg(test)]
mod build_experiment;
mod changed_symbols;
mod chunker;
mod civil;
mod cli_limits;
mod compression_experiment;
mod continuation;
mod envelope;
mod feedback;
mod flusher;
mod fuzzy_snapshot;
mod instructions;
mod license;
mod lifecycle;
mod multi_root;
mod paging;
mod parent;
mod response;
mod router;
mod schemas;
mod server;
mod siblings;
mod state;
mod telemetry;
mod tools;
mod warmer;
mod workspace;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// FFF initial scans share process-wide admission. Keep each lexical fixture's
/// setup, deadline assertions, and teardown together while other tests run.
#[cfg(test)]
fn lexical_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GUARD.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg_attr(test, derive(Debug))]
struct Cli {
    idle_timeout: Option<std::time::Duration>,
    limits: cli_limits::CliLimits,
    roots: Vec<PathBuf>,
    no_telemetry: bool,
    /// Override the configured semantic tier for this process. `None` leaves
    /// the config alone (which is off by default). The tier costs an eager
    /// whole-workspace embed, so the way *in* has to be reachable where MCP
    /// clients actually configure a server — their args array — not only in a
    /// file nobody opens.
    semantic_override: Option<bool>,
    /// `--no-semantic` was passed. It is obsolete now the tier is off by
    /// default; still honoured so existing configs keep starting, and reported
    /// by `server_status` so the operator learns to drop it.
    deprecated_no_semantic: bool,
}

fn parse_args() -> Result<Option<Cli>, String> {
    parse_args_from(std::env::args().skip(1))
}

/// Split from [`parse_args`] so the flag rules are unit-testable without a
/// process. `--no-semantic` is deliberately still accepted while absent from the
/// usage string: rejecting it would stop every config written against the
/// on-by-default era from starting at all.
fn parse_args_from(args: impl Iterator<Item = String>) -> Result<Option<Cli>, String> {
    let mut roots = Vec::new();
    let mut limits = cli_limits::CliLimits::default();
    let mut idle_timeout = None;
    let mut idle_timeout_seen = false;
    let mut no_telemetry = false;
    let mut semantic = false;
    let mut no_semantic = false;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "scout {VERSION}\n\
--root <path>                 Workspace root; repeat for up to 16 roots\n\
--semantic                    Enable semantic search\n\
--no-telemetry                Accepted for compatibility; this version sends no telemetry\n\
--find-budget <N|Nms|Ns|0>    Integer duration; 0 disables the deadline\n\
                             Defaults: strict 20000ms, fuzzy content 3000ms\n\
--parse-cap <N>               Positive structural file cap (default: 2000)\n\
--take-max <N>                Positive page size cap (default: 200)\n\
--load <low|medium|high|full>  Worker allocation (default: high)\n\
--version                     Print version\n\
--idle-timeout-secs <N>        Exit after N idle seconds; default 0 disables it\n\
CLI limits override workspace configuration, including after load.\n\
Semantic eviction has a separate 30-minute default. Parent exit stops Scout.\n\
Example: scout --find-budget 10s --parse-cap 4000 --load low"
                );
                return Ok(None);
            }
            "--find-budget" | "--parse-cap" | "--take-max" | "--load" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                limits.parse(&arg, &value)?;
            }
            "--idle-timeout-secs" => {
                if idle_timeout_seen {
                    return Err("pass --idle-timeout-secs only once".into());
                }
                idle_timeout_seen = true;
                idle_timeout = lifecycle::parse_idle_seconds(
                    &args.next().ok_or("--idle-timeout-secs requires a value")?,
                )?;
            }
            "--version" | "-V" => {
                println!("scout {VERSION}");
                return Ok(None);
            }
            "--root" => {
                let value = args.next().ok_or("--root requires a path")?;
                roots.push(PathBuf::from(value));
            }
            "--no-telemetry" => no_telemetry = true,
            "--semantic" => semantic = true,
            "--no-semantic" => no_semantic = true,
            other => {
                return Err(format!(
                    "unknown argument '{other}'. Supported: --root <path>, --semantic, --no-telemetry, --version, --find-budget, --parse-cap, --take-max, --load, --idle-timeout-secs, --help"
                ));
            }
        }
    }
    if semantic && no_semantic {
        return Err("pass at most one of --semantic and --no-semantic".to_string());
    }
    let semantic_override = match (semantic, no_semantic) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    Ok(Some(Cli {
        idle_timeout,
        limits,
        roots,
        no_telemetry,
        semantic_override,
        deprecated_no_semantic: no_semantic,
    }))
}

fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(Some(cli)) => cli,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scout: {e}");
            return ExitCode::FAILURE;
        }
    };

    let parent = parent::Parent::capture().map_err(|error| {
        eprintln!("scout: parent monitoring is unavailable: {error}. Stdin closure and the configured idle timeout still apply.");
    }).ok();

    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("scout: cannot determine working directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Root resolution order: --root > MCP roots > the git worktree enclosing
    // cwd > cwd. Scout passes no MCP roots, by decision (#533, item 4): a client's
    // roots reach a server only through a `roots/list` request, which SEP-2260 lets
    // a server issue only while handling one of the client's own requests — startup
    // is not one — and the roots API is deprecated in rmcp 3.1.4 (SEP-2577). Among
    // scout's CLI-agent clients roots is rare and, where present (Claude Code,
    // Cursor), static: no `notifications/roots/list_changed`, so an auto-repoint would
    // almost never fire. Explicit `load` is the repoint primitive. The `mcp_roots` parameter
    // below is a dormant resolver slot with no MCP bridge feeding it — kept for the day that
    // changes — see docs/specs/design/scout-architecture.md.
    let roots = if cli.roots.is_empty() {
        match scout_core::root::resolve_root(None, &[], &cwd) {
            Ok(root) => vec![root],
            Err(error) => {
                eprintln!("scout: invalid workspace root: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        if cli.roots.len() > workspace::MAX_ROOTS {
            eprintln!("scout: at most 16 startup roots are allowed");
            return ExitCode::FAILURE;
        }
        let roots: Result<Vec<_>, _> = cli
            .roots
            .iter()
            .map(|root| scout_core::root::canonical_dir(root))
            .collect();
        match roots {
            Ok(roots) => roots,
            Err(error) => {
                eprintln!("scout: invalid workspace root: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    let telemetry = telemetry::Telemetry::init(cli.no_telemetry);
    let feedback = feedback::Feedback::init(cli.no_telemetry, &telemetry);
    let workspace = match workspace::Workspace::start(
        roots,
        telemetry.clone(),
        feedback,
        cli.semantic_override,
        cli.deprecated_no_semantic,
        cli.limits,
    ) {
        Ok(workspace) => Arc::new(workspace),
        Err(error) => {
            eprintln!("scout: {error}");
            return ExitCode::FAILURE;
        }
    };
    telemetry.record_server_started();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("scout: cannot start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let exit = runtime.block_on(async {
        let activity = lifecycle::Activity::new();
        let handler = lifecycle::TrackedService {
            handler: server::ScoutHandler::new(Arc::clone(&workspace)),
            activity: Arc::clone(&activity),
        };
        let monitor = lifecycle::wait(&activity, cli.idle_timeout, parent.as_ref());
        tokio::pin!(monitor);
        let initialized = tokio::select! {
            result = rmcp::serve_server(handler, rmcp::transport::io::stdio()) => result,
            reason = &mut monitor => {
                eprintln!("scout: {reason}; shutting down");
                return ExitCode::SUCCESS;
            }
        };
        let service = match initialized {
            Ok(s) => s,
            Err(e) => {
                eprintln!("scout: MCP initialize failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        let cancel = service.cancellation_token();
        let waiting = service.waiting();
        tokio::pin!(waiting);
        let result = tokio::select! {
            result = &mut waiting => result,
            reason = &mut monitor => {
                eprintln!("scout: {reason}; shutting down");
                cancel.cancel();
                waiting.await
            }
        };
        match result {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("scout: server task failed: {e}");
                ExitCode::FAILURE
            }
        }
    });

    // Order matters, and it is not the order `Drop` would give. The warmer can
    // be finishing a build as the MCP connection closes, and it records that
    // build to telemetry — but `flush_and_shutdown` drains the queue once and
    // never runs again, so anything enqueued after it is lost. Stop and join the
    // warmer first. Letting `state` fall out of scope would not do it: tasks in
    // the async runtime hold their own `Arc<AppState>` clones.
    // Stop the workspace that is actually current: a `load` since startup swaps
    // the initial state out (and already stopped it), so the live one is here.
    workspace.stop_background();
    telemetry.flush_and_shutdown();
    // Tokio's stdin reader cannot interrupt a blocking read while the client
    // holds its pipe open. Do not let runtime Drop undo the idle shutdown.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    exit
}

#[cfg(test)]
mod tests {
    #[test]
    fn process_idle_timeout_is_opt_in_and_rejects_duplicates() {
        assert!(parse(&[]).unwrap().unwrap().idle_timeout.is_none());
        assert!(
            parse(&["--idle-timeout-secs", "0"])
                .unwrap()
                .unwrap()
                .idle_timeout
                .is_none()
        );
        assert_eq!(
            parse(&["--idle-timeout-secs", "1"])
                .unwrap()
                .unwrap()
                .idle_timeout,
            Some(std::time::Duration::from_secs(1))
        );
        assert!(parse(&["--idle-timeout-secs"]).is_err());
        assert!(parse(&["--idle-timeout-secs", "0", "--idle-timeout-secs", "1"]).is_err());
    }
    #[test]
    fn limit_flags_require_values() {
        for flag in ["--find-budget", "--parse-cap", "--take-max", "--load"] {
            assert!(parse(&[flag]).is_err());
        }
        assert!(parse(&["--help"]).unwrap().is_none());
    }

    #[test]
    fn version_constant_matches_workspace() {
        assert_eq!(super::VERSION, env!("CARGO_PKG_VERSION"));
        assert!(!super::VERSION.is_empty());
    }

    fn parse(args: &[&str]) -> Result<Option<super::Cli>, String> {
        super::parse_args_from(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn no_semantic_flags_leaves_the_config_alone() {
        let cli = parse(&[]).unwrap().unwrap();
        assert_eq!(cli.semantic_override, None);
        assert!(!cli.deprecated_no_semantic);
    }

    #[test]
    fn semantic_flag_opts_in() {
        // The tier is off by default, so this is the only way in from an MCP
        // client's args array.
        let cli = parse(&["--semantic"]).unwrap().unwrap();
        assert_eq!(cli.semantic_override, Some(true));
        assert!(!cli.deprecated_no_semantic);
    }

    #[test]
    fn no_semantic_still_parses_and_is_marked_obsolete() {
        // Rejecting it would stop every config written against the
        // on-by-default era from starting at all.
        let cli = parse(&["--no-semantic"]).unwrap().unwrap();
        assert_eq!(cli.semantic_override, Some(false));
        assert!(cli.deprecated_no_semantic);
    }

    #[test]
    fn both_semantic_flags_are_an_error() {
        let err = parse(&["--semantic", "--no-semantic"]).unwrap_err();
        assert!(err.contains("at most one"), "{err}");
        assert!(
            err.contains("--semantic") && err.contains("--no-semantic"),
            "{err}"
        );
    }

    #[test]
    fn the_usage_string_no_longer_advertises_no_semantic() {
        let err = parse(&["--nope"]).unwrap_err();
        assert!(err.contains("--semantic"), "{err}");
        assert!(
            !err.contains("--no-semantic"),
            "the obsolete flag must not be advertised: {err}"
        );
    }
}
