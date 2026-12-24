//! `send_feedback`: the one scout tool that carries authored text off the machine
//! (the feedback service contract). It reports a gap to the scout developers as a public GitHub issue.
//!
//! It is not telemetry and cannot share the telemetry client. Telemetry is fire-and-forget: it
//! batches, spools, and swallows every response. Feedback must read the worker's answer and tell
//! the agent what was published, so it has its own synchronous client, its own endpoint, and its
//! own kill switch on top of the telemetry opt-outs.
//!
//! Nothing here writes to disk, and nothing is retried on the caller's behalf: a report that did
//! not reach the worker is reported as not sent, never as queued.

pub mod client;
pub mod scrub;
pub mod validate;

use crate::telemetry::{self, Telemetry, install};
use client::{Poster, Transport};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Baked at release build time; absent or empty ⇒ feedback hard-disabled, exactly as telemetry's
/// endpoint is. CI, dev and alpha builds bake nothing.
pub const ENDPOINT: Option<&str> = option_env!("SCOUT_FEEDBACK_ENDPOINT");

pub const PRODUCT: &str = "scout";
pub const MAX_PER_SESSION: u32 = 5;

/// Portfolio-wide, not `SCOUT_FEEDBACK`: one switch turns the tool off in every GliderMCP product.
pub const KILL_SWITCH_VAR: &str = "GLIDER_FEEDBACK";

/// Stable codes for why the tool is off, so `server_status` reports the cause rather than a bare
/// `enabled: false` that leaves "why did nothing happen?" unanswerable.
pub mod reasons {
    pub const NO_ENDPOINT: &str = "no_endpoint";
    pub const OPTED_OUT_FLAG: &str = "opted_out_flag";
    pub const OPTED_OUT_ENV: &str = "opted_out_env";
    pub const OPTED_OUT_FEEDBACK_ENV: &str = "opted_out_feedback_env";
    pub const INSTALL_ID_UNAVAILABLE: &str = "install_id_unavailable";
}

/// Why a report was refused. Nothing was stored and nothing was published.
pub mod refusal {
    pub const INVALID: &str = "invalid";
    pub const RETRY_EXPIRED: &str = "retry_expired";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const SESSION_QUOTA: &str = "session_quota";
    /// The worker answered 400, 413 or 415 to a report this client accepted: a client defect.
    pub const REJECTED: &str = "rejected";
}

/// The worker's status for a stored report.
pub mod sent {
    pub const FILED: &str = "filed";
    pub const DUPLICATE: &str = "duplicate";
    pub const QUEUED: &str = "queued";
    /// GitHub refused it in a way retrying cannot fix. An operator has to look at it.
    pub const FAILED: &str = "failed";
}

/// Why no answer came back. No row exists, so the same report may be sent again later.
pub mod not_sent {
    pub const NETWORK: &str = "network";
    pub const TIMEOUT: &str = "timeout";
    pub const SERVER_ERROR: &str = "server_error";
    /// The server answered and the answer proved nothing: a 2xx whose body names no issue and no
    /// stored report. It may or may not hold the report, so the caller promises nothing and does
    /// not invite a resend.
    pub const UNCONFIRMED: &str = "unconfirmed";
}

/// What the agent supplied, before validation.
pub struct Input {
    pub category: String,
    pub message: String,
    pub related_tool: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub other_mcp_servers: Vec<String>,
}

/// The authored fields exactly as sent: validated, and the message NFC-normalized. The tool
/// result echoes this, so the user sees in the conversation what left the machine. It never
/// carries an install id or a session id.
#[derive(Clone, PartialEq)]
pub struct Report {
    pub category: String,
    pub message: String,
    pub related_tool: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub other_mcp_servers: Vec<String>,
}

/// The public product facts the report carried. No identifier is among them.
pub struct Facts {
    pub product: &'static str,
    pub product_version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    pub runtime: &'static str,
}

pub fn facts() -> Facts {
    Facts {
        product: PRODUCT,
        product_version: env!("CARGO_PKG_VERSION"),
        os: telemetry::os_token(),
        arch: telemetry::arch_token(),
        // Scout is a native binary: there is no runtime version to report, and the worker's
        // pattern accepts the word.
        runtime: "native",
    }
}

pub enum Outcome {
    /// The tool is off; the reason is one of [`reasons`].
    Disabled { reason: &'static str },
    /// Refused locally (validation, scrub, session quota) or by the worker (422, 429, 4xx).
    Refused {
        reason: String,
        field: Option<String>,
        detail: String,
        retry_after_seconds: Option<u64>,
    },
    /// The worker stored the report. `issue_url` is set for filed and duplicate only.
    Sent {
        report_id: String,
        status: &'static str,
        issue_url: Option<String>,
        report: Report,
    },
    /// A failure before storage. The worker holds nothing, so the caller must not say "queued".
    NotSent {
        report_id: String,
        cause: &'static str,
        http_status: Option<u16>,
        report: Report,
    },
}

/// Everything the gating ladder reads, injected. The environment is read once, in [`Feedback::init`],
/// so tests stay hermetic: the test harness runs in parallel and `set_var` is unsafe.
pub struct EnvView<'a> {
    pub endpoint: Option<&'a str>,
    /// The `--no-telemetry` CLI flag, which disables feedback as well.
    pub no_telemetry_flag: bool,
    pub do_not_track: Option<&'a str>,
    pub glider_feedback: Option<&'a str>,
}

/// Ordered most-fundamental first, as telemetry is: the reported reason is the one worth acting
/// on. With no endpoint, clearing an opt-out would change nothing, and the telemetry opt-outs
/// outrank the feedback switch because they disable both channels.
///
/// An **unset** `GLIDER_FEEDBACK` is not falsy: the kill switch defaults to off, so the tool
/// defaults to on.
pub fn resolve_endpoint(env: &EnvView<'_>) -> Result<String, &'static str> {
    let endpoint = env.endpoint.unwrap_or_default().trim();
    if endpoint.is_empty() {
        return Err(reasons::NO_ENDPOINT);
    }
    if env.no_telemetry_flag {
        return Err(reasons::OPTED_OUT_FLAG);
    }
    if env.do_not_track.is_some_and(telemetry::is_truthy) {
        return Err(reasons::OPTED_OUT_ENV);
    }
    if env.glider_feedback.is_some_and(telemetry::is_falsy) {
        return Err(reasons::OPTED_OUT_FEEDBACK_ENV);
    }
    Ok(endpoint.to_string())
}

/// The words behind a reason code, for `server_status.feedback.detail`.
pub fn describe(reason: &str) -> Option<&'static str> {
    match reason {
        reasons::NO_ENDPOINT => Some(
            "Scout is frozen, so this build has no feedback endpoint; send_feedback sends nothing.",
        ),
        reasons::OPTED_OUT_FLAG => Some(
            "The server was started with --no-telemetry, which also disables feedback; send_feedback sends nothing.",
        ),
        reasons::OPTED_OUT_ENV => Some("DO_NOT_TRACK is set; send_feedback sends nothing."),
        reasons::OPTED_OUT_FEEDBACK_ENV => {
            Some("GLIDER_FEEDBACK is set to a falsy value; send_feedback sends nothing.")
        }
        reasons::INSTALL_ID_UNAVAILABLE => Some(
            "Feedback is configured and opted in, but the anonymous install id could not be written, so send_feedback sends nothing. Check that the home directory is writable.",
        ),
        _ => None,
    }
}

const RETRY_LIFETIME: Duration = Duration::from_secs(29 * 24 * 60 * 60);
type Clock = Box<dyn Fn() -> (SystemTime, Instant) + Send + Sync>;

struct ReportAge {
    created: (SystemTime, Instant),
    last: (SystemTime, Instant),
    expired: bool,
}

impl ReportAge {
    fn expired(&mut self, now: (SystemTime, Instant)) -> bool {
        self.expired |= now.0 < self.last.0
            || now.1 < self.last.1
            || !now
                .0
                .duration_since(self.created.0)
                .is_ok_and(|age| age < RETRY_LIFETIME)
            || !now
                .1
                .checked_duration_since(self.created.1)
                .is_some_and(|age| age < RETRY_LIFETIME);
        self.last = now;
        self.expired
    }
}

struct CachedReport {
    body: String,
    report: Report,
    attempt: Mutex<ReportAge>,
}

struct Inner {
    clock: Clock,
    reports: Mutex<HashMap<String, Arc<CachedReport>>>,
    submitted: Mutex<HashSet<String>>,
    endpoint: String,
    install_id: String,
    session_id: String,
    poster: Poster,
    /// The five-per-session cap. One conditional exchange, never a count followed by a write.
    taken: AtomicU32,
}

/// The feedback handle: cheap to clone, and every method answers with a reason when disabled.
#[derive(Clone)]
pub struct Feedback {
    inner: Option<Arc<Inner>>,
    disabled_reason: Option<&'static str>,
}

impl Feedback {
    /// Production init: the baked endpoint, the real environment, the shared install id under
    /// `~/.glidermcp`, and a real HTTP poster.
    ///
    /// Call this **after** `Telemetry::init`. Telemetry reports `firstRun` from whether it created
    /// the shared install id, so a feedback client that created the file first would make a
    /// genuine first run report as a returning one.
    pub fn init(no_telemetry_flag: bool, telemetry: &Telemetry) -> Feedback {
        let do_not_track = std::env::var("DO_NOT_TRACK").ok();
        let kill_switch = std::env::var(KILL_SWITCH_VAR).ok();
        let endpoint = resolve_endpoint(&EnvView {
            endpoint: ENDPOINT,
            no_telemetry_flag,
            do_not_track: do_not_track.as_deref(),
            glider_feedback: kill_switch.as_deref(),
        });

        // Nothing below this point may touch shared state: a build with no endpoint, or a run
        // with any opt-out set, must not create a persistent identifier for a feature it has
        // already decided is off.
        let endpoint = match endpoint {
            Ok(endpoint) => Ok(endpoint),
            Err(reason) => return Feedback::disabled(reason),
        };

        // The worker's per-install cap is the spam guard on a public issue tracker, so an id that
        // changes every run defeats it. Telemetry can live with the session-local fallback; this
        // cannot, and says so rather than quietly spending somebody else's allowance.
        let install_id = match install::glidermcp_dir() {
            Some(dir) => match install::read_or_create_install_id_detailed(&dir) {
                (id, _, true) => Ok(id),
                (_, _, false) => Err(reasons::INSTALL_ID_UNAVAILABLE),
            },
            None => Err(reasons::INSTALL_ID_UNAVAILABLE),
        };

        // The session telemetry reports, so a report links to its telemetry data. With telemetry
        // off there is nothing to link to, and a fresh id is as good as any.
        let session_id = telemetry
            .session_id()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        Feedback::init_with(endpoint, install_id, session_id, client::http_poster())
    }

    /// Seam for tests: no environment read, no filesystem, no network.
    pub fn init_with(
        endpoint: Result<String, &'static str>,
        install_id: Result<String, &'static str>,
        session_id: String,
        poster: Poster,
    ) -> Feedback {
        Self::init_with_clock(
            endpoint,
            install_id,
            session_id,
            poster,
            Box::new(|| (SystemTime::now(), Instant::now())),
        )
    }

    fn init_with_clock(
        endpoint: Result<String, &'static str>,
        install_id: Result<String, &'static str>,
        session_id: String,
        poster: Poster,
        clock: Clock,
    ) -> Feedback {
        let (endpoint, install_id) = match (endpoint, install_id) {
            (Ok(e), Ok(i)) => (e, i),
            (Err(reason), _) | (_, Err(reason)) => return Feedback::disabled(reason),
        };
        // The worker refuses a report whose identifiers are not GUIDs, and it answers 400 with a
        // field name the operator never sees. An id that cannot be sent is one that is not there.
        if !validate::is_guid(&install_id) {
            return Feedback::disabled(reasons::INSTALL_ID_UNAVAILABLE);
        }
        // A session id is not worth disabling the tool for: nothing is linkable without it, which
        // is the same position a build with telemetry off is already in.
        let session_id = if validate::is_guid(&session_id) {
            session_id
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        Feedback {
            inner: Some(Arc::new(Inner {
                clock,
                endpoint,
                install_id,
                session_id,
                poster,
                taken: AtomicU32::new(0),
                reports: Mutex::new(HashMap::new()),
                submitted: Mutex::new(HashSet::new()),
            })),
            disabled_reason: None,
        }
    }

    /// Sends nothing, ever, and reports why.
    pub fn disabled(reason: &'static str) -> Feedback {
        Feedback {
            inner: None,
            disabled_reason: Some(reason),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn disabled_reason(&self) -> Option<&'static str> {
        self.disabled_reason
    }

    pub fn max_per_session(&self) -> u32 {
        MAX_PER_SESSION
    }

    /// Nothing is left when the tool is off, because nothing can be spent.
    pub fn remaining_this_session(&self) -> u32 {
        match &self.inner {
            Some(inner) => MAX_PER_SESSION.saturating_sub(inner.taken.load(Ordering::SeqCst)),
            None => 0,
        }
    }

    fn try_take(inner: &Inner) -> bool {
        loop {
            let current = inner.taken.load(Ordering::SeqCst);
            if current >= MAX_PER_SESSION {
                return false;
            }
            if inner
                .taken
                .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    /// Validate, scrub, take a quota slot, then post once. Blocking, because the agent is waiting
    /// on the answer.
    ///
    /// A local refusal costs no quota. The cap counts distinct reports attempted, including uncertain results.
    pub fn send(&self, input: Input) -> Outcome {
        self.send_with_id(input, None)
    }

    pub fn try_mark_submitted(&self, report_id: &str) -> bool {
        self.inner.as_ref().is_some_and(|inner| {
            if !inner.reports.lock().unwrap().contains_key(report_id) {
                return false;
            }
            inner
                .submitted
                .lock()
                .unwrap()
                .insert(report_id.to_string())
        })
    }

    pub fn send_with_id(&self, input: Input, retry_id: Option<&str>) -> Outcome {
        let Some(inner) = &self.inner else {
            return Outcome::Disabled {
                reason: self.disabled_reason.unwrap_or(reasons::NO_ENDPOINT),
            };
        };

        let report = match validate::validate(input) {
            Ok(report) => report,
            Err(invalid) => {
                return Outcome::Refused {
                    reason: refusal::INVALID.to_string(),
                    field: Some(invalid.field.to_string()),
                    detail: invalid.detail,
                    retry_after_seconds: None,
                };
            }
        };

        // The product's own fields go through the same wire rules, so an unusual build fails here
        // with a named field instead of as an opaque 400 from the worker.
        let facts = facts();
        for (field, value) in [
            ("productVersion", facts.product_version),
            ("runtime", facts.runtime),
        ] {
            if !validate::is_version_or_runtime(value) {
                return Outcome::Refused {
                    reason: refusal::INVALID.to_string(),
                    field: Some(field.to_string()),
                    detail: format!(
                        "{field} does not fit the wire schema; this is a product defect"
                    ),
                    retry_after_seconds: None,
                };
            }
        }

        if let Some((reason, field)) = scrub::scrub_all(&validate::authored_strings(&report)) {
            return Outcome::Refused {
                reason: reason.to_string(),
                field: Some(field.to_string()),
                detail: scrub::explain(reason).to_string(),
                retry_after_seconds: None,
            };
        }

        if let Some(id) = retry_id {
            let cached = inner
                .reports
                .lock()
                .unwrap()
                .get(&id.to_ascii_lowercase())
                .cloned();
            let refusal = |detail: &str| Outcome::Refused {
                reason: refusal::INVALID.to_string(),
                field: Some("reportId".into()),
                detail: detail.into(),
                retry_after_seconds: None,
            };
            if !validate::is_guid(id) {
                return refusal("reportId must identify a report from this service session");
            }
            let Some(cached) = cached else {
                return refusal("reportId must identify a report from this service session");
            };
            if report != cached.report {
                return refusal("retry fields must match the original report");
            }
            return Self::post(inner, &id.to_ascii_lowercase(), &cached);
        }

        if !Feedback::try_take(inner) {
            return Outcome::Refused {
                reason: refusal::SESSION_QUOTA.to_string(),
                field: None,
                detail: format!(
                    "this session already sent its {MAX_PER_SESSION} reports; start a new session to send more"
                ),
                retry_after_seconds: None,
            };
        }

        // A fresh id per report, generated before the first attempt. The issue publishes it, so it
        // must never equal the install id or the session id the worker keeps private.
        let report_id = loop {
            let candidate = uuid::Uuid::new_v4().to_string();
            if candidate != inner.install_id && candidate != inner.session_id {
                break candidate;
            }
        };

        let body = client::envelope_json(
            &report_id,
            &inner.install_id,
            &inner.session_id,
            &facts,
            &report,
        );
        let created = (inner.clock)();
        let cached = Arc::new(CachedReport {
            body,
            report,
            attempt: Mutex::new(ReportAge {
                created,
                last: created,
                expired: false,
            }),
        });
        inner
            .reports
            .lock()
            .unwrap()
            .insert(report_id.clone(), Arc::clone(&cached));
        Self::post(inner, &report_id, &cached)
    }

    fn post(inner: &Inner, id: &str, cached: &CachedReport) -> Outcome {
        let mut age = cached.attempt.lock().unwrap();
        if age.expired((inner.clock)()) {
            return Outcome::Refused {
                reason: refusal::RETRY_EXPIRED.into(),
                field: Some("reportId".into()),
                detail:
                    "This report can no longer be retried safely. Do not submit it under a new ID."
                        .into(),
                retry_after_seconds: None,
            };
        }
        let report_id = id.to_string();
        let report = cached.report.clone();
        match (inner.poster)(&inner.endpoint, &cached.body) {
            Ok((status, text)) => client::map(status, &text, &report_id, report),
            Err(Transport::Timeout) => Outcome::NotSent {
                report_id,
                cause: not_sent::TIMEOUT,
                http_status: None,
                report,
            },
            Err(Transport::Network) => Outcome::NotSent {
                report_id,
                cause: not_sent::NETWORK,
                http_status: None,
                report,
            },
        }
    }

    /// The `feedback` block of `server_status`.
    pub fn status_json(&self) -> Value {
        let reason = self.disabled_reason();
        json!({
            "enabled": self.enabled(),
            "reason": reason,
            "detail": reason.and_then(describe),
            "remainingThisSession": self.remaining_this_session(),
            "maxPerSession": self.max_per_session(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    const SESSION: &str = "33333333-3333-3333-3333-333333333333";
    const INSTALL: &str = "22222222-2222-2222-2222-222222222222";

    fn env<'a>(
        endpoint: Option<&'a str>,
        flag: bool,
        dnt: Option<&'a str>,
        kill: Option<&'a str>,
    ) -> EnvView<'a> {
        EnvView {
            endpoint,
            no_telemetry_flag: flag,
            do_not_track: dnt,
            glider_feedback: kill,
        }
    }

    struct Recorder {
        calls: Arc<AtomicUsize>,
        bodies: Arc<Mutex<Vec<String>>>,
    }

    impl Recorder {
        fn new() -> Recorder {
            Recorder {
                calls: Arc::new(AtomicUsize::new(0)),
                bodies: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn poster(&self, status: u16, body: &'static str) -> Poster {
            let calls = Arc::clone(&self.calls);
            let bodies = Arc::clone(&self.bodies);
            Box::new(move |_endpoint, sent| {
                calls.fetch_add(1, Ordering::SeqCst);
                bodies.lock().unwrap().push(sent.to_string());
                Ok((status, body.to_string()))
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn last_body(&self) -> Value {
            let bodies = self.bodies.lock().unwrap();
            serde_json::from_str(bodies.last().expect("a post")).unwrap()
        }
    }

    const FILED: &str = r#"{"issueUrl":"https://example/issues/1","status":"filed"}"#;

    fn feedback(recorder: &Recorder) -> Feedback {
        Feedback::init_with(
            Ok("https://feedback.example/v1/feedback".into()),
            Ok(INSTALL.into()),
            SESSION.into(),
            recorder.poster(200, FILED),
        )
    }

    fn praise(message: &str) -> Input {
        Input {
            category: "praise".into(),
            message: message.into(),
            related_tool: None,
            harness: None,
            model: None,
            other_mcp_servers: Vec::new(),
        }
    }

    #[test]
    fn retries_expire_at_the_original_boundary_for_either_clock() {
        for wall in [true, false] {
            let recorder = Recorder::new();
            let origin = (SystemTime::now(), Instant::now());
            let now = Arc::new(Mutex::new(origin));
            let clock = Arc::clone(&now);
            let service = Feedback::init_with_clock(
                Ok("https://feedback.example".into()),
                Ok(INSTALL.into()),
                SESSION.into(),
                recorder.poster(200, FILED),
                Box::new(move || *clock.lock().unwrap()),
            );
            service.send(praise("fine"));
            let original = recorder.last_body();
            let id = original["reportId"].as_str().unwrap();
            let near = RETRY_LIFETIME - Duration::from_secs(1);
            *now.lock().unwrap() = (origin.0 + near, origin.1 + near);
            assert!(matches!(
                service.send_with_id(praise("fine"), Some(id)),
                Outcome::Sent { .. }
            ));
            if wall {
                now.lock().unwrap().0 = origin.0 + RETRY_LIFETIME;
            } else {
                now.lock().unwrap().1 = origin.1 + RETRY_LIFETIME;
            }
            match service.send_with_id(praise("fine"), Some(id)) {
                Outcome::Refused { reason, detail, .. } => {
                    assert_eq!(reason, refusal::RETRY_EXPIRED);
                    assert!(detail.contains("Do not submit it under a new ID"));
                }
                _ => panic!("retry must expire"),
            }
            *now.lock().unwrap() = origin;
            assert!(matches!(
                service.send_with_id(praise("fine"), Some(id)),
                Outcome::Refused { .. }
            ));
            assert_eq!(recorder.calls(), 2);
            assert_eq!(service.remaining_this_session(), 4);
        }
    }

    #[test]
    fn retry_checks_expiry_after_the_attempt_lock_and_latches_clock_rollback() {
        let recorder = Recorder::new();
        let origin = (SystemTime::now(), Instant::now());
        let now = Arc::new(Mutex::new(origin));
        let clock = Arc::clone(&now);
        let service = Feedback::init_with_clock(
            Ok("https://feedback.example".into()),
            Ok(INSTALL.into()),
            SESSION.into(),
            recorder.poster(200, FILED),
            Box::new(move || *clock.lock().unwrap()),
        );
        service.send(praise("fine"));
        let original = recorder.last_body();
        let id = original["reportId"].as_str().unwrap();
        let cached = service
            .inner
            .as_ref()
            .unwrap()
            .reports
            .lock()
            .unwrap()
            .get(id)
            .unwrap()
            .clone();
        let held = cached.attempt.lock().unwrap();
        std::thread::scope(|scope| {
            let pending = scope.spawn(|| service.send_with_id(praise("fine"), Some(id)));
            // Simulate a long suspend while this retry waits; monotonic time does not move.
            now.lock().unwrap().0 = origin.0 + RETRY_LIFETIME;
            drop(held);
            assert!(
                matches!(pending.join().unwrap(), Outcome::Refused { reason, .. } if reason == refusal::RETRY_EXPIRED)
            );
        });
        assert_eq!(recorder.calls(), 1);
        let mut age = ReportAge {
            created: origin,
            last: origin,
            expired: false,
        };
        assert!(age.expired((origin.0 - Duration::from_secs(1), origin.1)));
        assert!(age.expired(origin));
    }

    #[test]
    fn concurrent_retries_after_timeout_keep_one_envelope_and_serialize_posts() {
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let poster: Poster = {
            let bodies = Arc::clone(&bodies);
            let active = Arc::clone(&active);
            Box::new(move |_, body| {
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                let first = {
                    let mut recorded = bodies.lock().unwrap();
                    recorded.push(body.to_string());
                    recorded.len() == 1
                };
                std::thread::yield_now();
                active.fetch_sub(1, Ordering::SeqCst);
                if first {
                    Err(Transport::Timeout)
                } else {
                    Ok((202, r#"{"status":"queued"}"#.into()))
                }
            })
        };
        let service = Feedback::init_with(
            Ok("https://feedback.example".into()),
            Ok(INSTALL.into()),
            SESSION.into(),
            poster,
        );
        let id = match service.send(praise("fine")) {
            Outcome::NotSent { report_id, .. } => report_id,
            _ => panic!("first attempt must time out"),
        };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert!(matches!(
                        service.send_with_id(praise("fine"), Some(&id)),
                        Outcome::Sent { .. }
                    ));
                });
            }
        });
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 5);
        assert!(bodies.iter().all(|body| body == &bodies[0]));
        assert_eq!(service.remaining_this_session(), 4);
    }

    #[test]
    fn retries_preserve_envelope_and_quota_and_reject_foreign_or_changed_reports() {
        let recorder = Recorder::new();
        let service = feedback(&recorder);
        service.send(praise("fine"));
        let original = recorder.last_body();
        let id = original["reportId"].as_str().unwrap();
        assert!(service.try_mark_submitted(id));
        assert!(!service.try_mark_submitted(id));
        for i in 0..4 {
            service.send(praise(&format!("report {i}")));
        }
        assert!(matches!(
            service.send_with_id(praise("fine"), Some(id)),
            Outcome::Sent { .. }
        ));
        assert_eq!(recorder.last_body(), original);
        assert_eq!(service.remaining_this_session(), 0);
        for invalid in ["bad", SESSION, INSTALL] {
            assert!(matches!(
                service.send_with_id(praise("fine"), Some(invalid)),
                Outcome::Refused { .. }
            ));
        }
        assert!(matches!(
            service.send_with_id(praise("changed"), Some(id)),
            Outcome::Refused { .. }
        ));
        assert_eq!(recorder.calls(), 6);
    }

    #[test]
    fn the_reason_ladder_reports_the_most_fundamental_cause() {
        let ep = Some("https://feedback.example/v1/feedback");

        // No endpoint outranks every switch: clearing them would change nothing.
        assert_eq!(
            resolve_endpoint(&env(None, true, Some("1"), Some("0"))),
            Err(reasons::NO_ENDPOINT)
        );
        assert_eq!(
            resolve_endpoint(&env(Some("   "), false, None, None)),
            Err(reasons::NO_ENDPOINT)
        );
        assert_eq!(
            resolve_endpoint(&env(ep, true, Some("1"), Some("0"))),
            Err(reasons::OPTED_OUT_FLAG)
        );
        for truthy in ["1", "true", "YES", "on"] {
            assert_eq!(
                resolve_endpoint(&env(ep, false, Some(truthy), Some("1"))),
                Err(reasons::OPTED_OUT_ENV),
                "DO_NOT_TRACK={truthy}"
            );
        }
        for falsy in ["0", "false", "No", "off"] {
            assert_eq!(
                resolve_endpoint(&env(ep, false, None, Some(falsy))),
                Err(reasons::OPTED_OUT_FEEDBACK_ENV),
                "GLIDER_FEEDBACK={falsy}"
            );
        }
        // Unset, empty, or any other value leaves the default on.
        for on in [None, Some(""), Some("1"), Some("please")] {
            assert!(
                resolve_endpoint(&env(ep, false, None, on)).is_ok(),
                "{on:?}"
            );
        }
        // A truthy DO_NOT_TRACK is not cancelled by a truthy GLIDER_FEEDBACK.
        assert_eq!(
            resolve_endpoint(&env(ep, false, Some("1"), Some("1"))),
            Err(reasons::OPTED_OUT_ENV)
        );
    }

    #[test]
    fn a_disabled_service_sends_nothing_and_names_the_reason() {
        for reason in [
            reasons::NO_ENDPOINT,
            reasons::OPTED_OUT_FLAG,
            reasons::OPTED_OUT_ENV,
            reasons::OPTED_OUT_FEEDBACK_ENV,
            reasons::INSTALL_ID_UNAVAILABLE,
        ] {
            let service = Feedback::disabled(reason);
            assert!(!service.enabled());
            assert_eq!(service.remaining_this_session(), 0);
            match service.send(praise("fine")) {
                Outcome::Disabled { reason: got } => assert_eq!(got, reason),
                _ => panic!("a disabled service answers with its reason"),
            }
            let status = service.status_json();
            assert_eq!(status["enabled"], false);
            assert_eq!(status["reason"], reason);
            assert!(status["detail"].as_str().unwrap().contains("send_feedback"));
            assert_eq!(status["maxPerSession"], MAX_PER_SESSION);
        }
    }

    /// The worker validates the identifiers, and answers 400 naming a field the operator cannot
    /// see. A client that cannot produce a usable id says so instead.
    #[test]
    fn a_malformed_install_id_disables_feedback() {
        let recorder = Recorder::new();
        let service = Feedback::init_with(
            Ok("https://feedback.example/v1/feedback".into()),
            Ok("not-a-guid".into()),
            SESSION.into(),
            recorder.poster(200, FILED),
        );
        assert!(!service.enabled());
        assert_eq!(
            service.disabled_reason(),
            Some(reasons::INSTALL_ID_UNAVAILABLE)
        );
        assert_eq!(recorder.calls(), 0);
    }

    /// A session id that is not a GUID is replaced, not fatal: with telemetry off there is
    /// nothing to link a report to anyway.
    #[test]
    fn a_malformed_session_id_is_replaced() {
        let recorder = Recorder::new();
        let service = Feedback::init_with(
            Ok("https://feedback.example/v1/feedback".into()),
            Ok(INSTALL.into()),
            "not-a-guid".into(),
            recorder.poster(200, FILED),
        );
        assert!(service.enabled());
        assert!(matches!(service.send(praise("fine")), Outcome::Sent { .. }));
        let sent = recorder.last_body();
        assert!(validate::is_guid(sent["sessionId"].as_str().unwrap()));
    }

    #[test]
    fn an_install_id_that_cannot_be_persisted_disables_feedback() {
        let recorder = Recorder::new();
        let service = Feedback::init_with(
            Ok("https://feedback.example/v1/feedback".into()),
            Err(reasons::INSTALL_ID_UNAVAILABLE),
            SESSION.into(),
            recorder.poster(200, FILED),
        );
        assert!(!service.enabled());
        assert_eq!(
            service.disabled_reason(),
            Some(reasons::INSTALL_ID_UNAVAILABLE)
        );
        assert!(matches!(
            service.send(praise("fine")),
            Outcome::Disabled { .. }
        ));
        assert_eq!(recorder.calls(), 0);
    }

    #[test]
    fn the_session_quota_is_five_and_only_a_post_consumes_it() {
        let recorder = Recorder::new();
        let service = feedback(&recorder);

        // A local refusal costs nothing: neither the validator nor the scrubber reaches the wire.
        let mut bad = praise("fine");
        bad.category = "complaint".into();
        assert!(matches!(service.send(bad), Outcome::Refused { .. }));
        assert!(matches!(
            service.send(praise("crashes on C:\\Users\\dev\\app\\Program.cs")),
            Outcome::Refused { .. }
        ));
        assert_eq!(recorder.calls(), 0);
        assert_eq!(service.remaining_this_session(), MAX_PER_SESSION);

        for i in 0..MAX_PER_SESSION {
            assert!(matches!(
                service.send(praise(&format!("report number {i}"))),
                Outcome::Sent { .. }
            ));
            assert_eq!(service.remaining_this_session(), MAX_PER_SESSION - 1 - i);
        }
        match service.send(praise("one more")) {
            Outcome::Refused { reason, .. } => assert_eq!(reason, refusal::SESSION_QUOTA),
            _ => panic!("the sixth report is refused"),
        }
        assert_eq!(recorder.calls(), MAX_PER_SESSION as usize);
    }

    #[test]
    fn the_envelope_carries_the_session_id_and_a_distinct_report_id() {
        let recorder = Recorder::new();
        let service = feedback(&recorder);
        assert!(matches!(
            service.send(praise("no search mode returns callers of a symbol")),
            Outcome::Sent { .. }
        ));

        let body = recorder.last_body();
        assert_eq!(body["sessionId"], SESSION);
        assert_eq!(body["installId"], INSTALL);
        let report_id = body["reportId"].as_str().unwrap();
        assert!(validate::is_guid(report_id));
        assert_ne!(report_id, SESSION);
        assert_ne!(report_id, INSTALL);
        assert_eq!(body["product"], PRODUCT);
        assert_eq!(body["runtime"], "native");
    }

    #[test]
    fn a_transport_failure_is_reported_as_not_sent() {
        for (transport, cause) in [
            (Transport::Timeout, not_sent::TIMEOUT),
            (Transport::Network, not_sent::NETWORK),
        ] {
            let failing: Poster = Box::new(move |_e, _b| {
                Err(match transport {
                    Transport::Timeout => Transport::Timeout,
                    Transport::Network => Transport::Network,
                })
            });
            let service = Feedback::init_with(
                Ok("https://feedback.example/v1/feedback".into()),
                Ok(INSTALL.into()),
                SESSION.into(),
                failing,
            );
            match service.send(praise("fine")) {
                Outcome::NotSent {
                    cause: got,
                    report_id,
                    ..
                } => {
                    assert_eq!(got, cause);
                    assert!(validate::is_guid(&report_id));
                }
                _ => panic!("a transport failure stores nothing"),
            }
            // The attempt reached the wire, so it spent a slot.
            assert_eq!(service.remaining_this_session(), MAX_PER_SESSION - 1);
        }
    }

    #[test]
    fn the_status_block_counts_down_as_reports_are_sent() {
        let recorder = Recorder::new();
        let service = feedback(&recorder);
        let before = service.status_json();
        assert_eq!(before["enabled"], true);
        assert!(before["reason"].is_null());
        assert!(before["detail"].is_null());
        assert_eq!(before["remainingThisSession"], MAX_PER_SESSION);

        assert!(matches!(service.send(praise("fine")), Outcome::Sent { .. }));
        assert_eq!(
            service.status_json()["remainingThisSession"],
            MAX_PER_SESSION - 1
        );
    }

    #[test]
    fn the_message_is_sent_nfc_normalized() {
        let recorder = Recorder::new();
        let service = feedback(&recorder);
        assert!(matches!(
            service.send(praise("cafe\u{301} search is slow")),
            Outcome::Sent { .. }
        ));
        assert_eq!(recorder.last_body()["message"], "caf\u{e9} search is slow");
    }
}
