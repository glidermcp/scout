//! Process activity is independent of the semantic tier's query clock.

use rmcp::ErrorData;
use rmcp::model::{ClientNotification, ClientRequest, ServerConfig, ServerResult};
use rmcp::service::{NotificationContext, RequestContext, RoleServer, Service};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Activity {
    state: Mutex<ActivityState>,
}

struct ActivityState {
    last_finished: Instant,
    active: usize,
    stopping: bool,
}

impl Activity {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ActivityState {
                last_finished: Instant::now(),
                active: 0,
                stopping: false,
            }),
        })
    }

    fn begin(self: &Arc<Self>) -> Result<RequestGuard, ErrorData> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopping {
            return Err(ErrorData::internal_error(
                "Scout shuts down after the idle timeout. Restart Scout to reconnect.",
                None,
            ));
        }
        state.active += 1;
        Ok(RequestGuard(Arc::clone(self)))
    }

    fn expire(&self, now: Instant, timeout: Duration) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.active == 0 && now.saturating_duration_since(state.last_finished) >= timeout {
            state.stopping = true;
        }
        state.stopping
    }
}

struct RequestGuard(Arc<Activity>);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active -= 1;
        state.last_finished = Instant::now();
    }
}

/// Wrap every MCP method, not only tools. Background work never enters this guard.
pub struct TrackedService {
    pub handler: crate::server::ScoutHandler,
    pub activity: Arc<Activity>,
}

impl Service<RoleServer> for TrackedService {
    async fn handle_request(
        &self,
        request: ClientRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<ServerResult, ErrorData> {
        let _guard = self.activity.begin()?;
        self.handler.handle_request(request, context).await
    }

    async fn handle_notification(
        &self,
        notification: ClientNotification,
        context: NotificationContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        let _guard = self.activity.begin()?;
        self.handler
            .handle_notification(notification, context)
            .await
    }

    fn get_info(&self) -> ServerConfig {
        Service::get_info(&self.handler)
    }

    fn supported_protocol_versions(
        &self,
    ) -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
        Service::supported_protocol_versions(&self.handler)
    }
}

pub fn parse_idle_seconds(value: &str) -> Result<Option<Duration>, String> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            "--idle-timeout-secs requires a nonnegative integer; 0 disables shutdown".into(),
        );
    }
    let seconds = value
        .parse::<u64>()
        .map_err(|_| "--idle-timeout-secs exceeds the supported duration")?;
    Ok((seconds != 0).then(|| Duration::from_secs(seconds)))
}

pub async fn wait(
    activity: &Activity,
    timeout: Option<Duration>,
    parent: Option<&crate::parent::Parent>,
) -> &'static str {
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if parent.is_some_and(|parent| parent.exited()) {
            return "the parent process exited";
        }
        if timeout.is_some_and(|timeout| activity.expire(Instant::now(), timeout)) {
            return "the client idle timeout expired";
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_active_request_prevents_expiry_and_completion_starts_a_full_interval() {
        let activity = Activity::new();
        let first = activity.begin().unwrap();
        let second = activity.begin().unwrap();
        let later = Instant::now() + Duration::from_secs(100);
        assert!(!activity.expire(later, Duration::from_secs(1)));
        drop(first);
        assert!(!activity.expire(later, Duration::from_secs(1)));
        drop(second);
        assert!(!activity.expire(Instant::now(), Duration::from_secs(1)));
        assert!(activity.expire(later, Duration::from_secs(1)));
        assert!(
            activity.begin().is_err(),
            "expiry seals admission atomically"
        );
    }

    #[test]
    fn semantic_and_process_clocks_are_independent_in_both_orders() {
        for process_first in [true, false] {
            let activity = Activity::new();
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(scout_semantic::SemanticEngine::with_embedder(
                dir.path(),
                &dir.path().join("vectors"),
                Box::new(scout_retrieval::FakeEmbedder::new(8)),
                Box::new(scout_retrieval::LineWindowChunker::new(40, 10)),
                "fake",
            ));
            let semantic = crate::state::SemanticSlot::new(crate::state::SemanticStatus::Loading);
            semantic.install(Arc::clone(&engine));
            engine.mark_warm();
            semantic.mark_ready();
            if process_first {
                assert!(activity.expire(
                    Instant::now() + Duration::from_secs(1),
                    Duration::from_millis(1)
                ));
                assert!(semantic.evict());
                semantic.request_rewarm();
                assert!(
                    activity.begin().is_err(),
                    "re-warm cannot reopen process admission"
                );
            } else {
                assert!(semantic.evict());
                semantic.request_rewarm();
                let request = activity.begin().unwrap();
                assert!(!activity.expire(
                    Instant::now() + Duration::from_secs(100),
                    Duration::from_secs(1)
                ));
                drop(request);
                assert!(
                    semantic.take_rewarm_request(),
                    "process activity must not consume semantic work"
                );
            }
        }
    }

    #[test]
    fn idle_values_are_bounded_integers_and_zero_disables() {
        assert_eq!(parse_idle_seconds("0").unwrap(), None);
        assert_eq!(
            parse_idle_seconds("30").unwrap(),
            Some(Duration::from_secs(30))
        );
        for bad in ["", "-1", "1.5", "1s", "18446744073709551616"] {
            assert!(parse_idle_seconds(bad).is_err());
        }
    }
}
