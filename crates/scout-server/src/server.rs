//! The rmcp `ServerHandler`: seven tools, hand-authored schemas, and the
//! telemetry wrapper around every call (the AddCallToolFilter analog). A
//! panic inside a tool is caught here: the caller gets a `success: false`
//! envelope, telemetry gets an error fingerprint, and the server lives on.

use crate::envelope::{Meta, fail};
use crate::instructions::{OPERATING_GUIDE, SERVER_INSTRUCTIONS};
use crate::response::{self, Detail};
use crate::telemetry::Outcome;
use crate::workspace::Workspace;
use crate::{schemas, tools};
use rmcp::ErrorData;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub struct ScoutHandler {
    pub workspace: Arc<Workspace>,
    client_recorded: AtomicBool,
}

impl ScoutHandler {
    pub fn new(workspace: Arc<Workspace>) -> ScoutHandler {
        ScoutHandler {
            workspace,
            client_recorded: AtomicBool::new(false),
        }
    }

    fn dispatch(&self, name: &str, arguments: Option<rmcp::model::JsonObject>) -> Option<String> {
        match name {
            // Workspace lifecycle: these operate on the swappable workspace, not
            // a loaded index, so they run whether or not one is currently loaded.
            "load" => Some(crate::multi_root::load(&self.workspace, arguments)),
            "unload" => Some(crate::multi_root::unload(&self.workspace, arguments)),
            // Diff → declarations (review primitive): operates on file text supplied
            // inline, so it needs no loaded index and runs like the lifecycle tools;
            // it only reads whether one is loaded for the completeness flag.
            "changed_symbols" => Some(crate::changed_symbols::changed_symbols(
                &self.workspace,
                arguments,
            )),
            // Feedback lives at workspace scope: it needs only its feedback client
            // and product facts, so it answers whether or not an index is loaded —
            // reporting a `load` that just failed is exactly when there is none.
            // The index revision it echoes is the current one, or 0 when unloaded.
            "send_feedback" => {
                let (state, generation) = self.workspace.current_with_generation();
                let revision = state.as_ref().map_or(0, |s| s.gate.revision());
                Some(tools::send_feedback(
                    self.workspace.feedback(),
                    self.workspace.telemetry(),
                    revision,
                    generation,
                    arguments,
                ))
            }
            // `server_status` answers whether or not an index is loaded: loaded it
            // reports the index, unloaded it still reports the process-scoped
            // license, telemetry, and feedback state through the workspace. The
            // state and its generation come from one snapshot so an unloaded answer
            // cannot borrow a concurrent load's generation.
            "server_status" => Some(crate::multi_root::status(&self.workspace)),
            "find" => Some(crate::multi_root::find(&self.workspace, arguments)),
            "sync" => Some(crate::multi_root::sync(&self.workspace, arguments)),
            _ => None,
        }
    }
}

impl ServerHandler for ScoutHandler {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default()
            .with_server_info(Implementation::new("scout", env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS);
        info.capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(schemas::all_tools()))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new("scout://guide", "Scout operating guide")
                .with_description("Search routes, response formats, coverage, continuation, grammars, and network effects.")
                .with_mime_type("text/plain"),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != "scout://guide" {
            return Err(ErrorData::invalid_params(
                "The resource is unknown. Read scout://guide.",
                None,
            ));
        }
        Ok(ReadResourceResult::new(vec![ResourceContents::text(
            OPERATING_GUIDE.as_str(),
            "scout://guide",
        )])
        .into())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        schemas::all_tools().into_iter().find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Record the MCP client token once (stdio = one client per process).
        if !self.client_recorded.swap(true, Ordering::Relaxed)
            && let Some(info) = context.peer.peer_info()
        {
            self.workspace
                .telemetry()
                .set_mcp_client(&info.client_info.name);
        }

        let name = request.name.to_string();
        let started = Instant::now();
        let mut arguments = request.arguments;
        let detail = match Detail::take(&mut arguments) {
            Ok(detail) => detail,
            Err(message) => {
                self.workspace.telemetry().record_tool_call(
                    &name,
                    started.elapsed(),
                    Outcome::Error,
                    None,
                );
                let (state, generation) = self.workspace.current_with_generation();
                let revision = state.as_ref().map_or(0, |s| s.gate.revision());
                return Ok(CallToolResult::success(vec![ContentBlock::text(fail(
                    message,
                    &Meta::new(revision, generation),
                ))])
                .into());
            }
        };
        // Only find needs request context for route and continuation display.
        // In particular, do not copy the full file texts in changed_symbols.
        let response_args = if name == "find" {
            arguments.clone()
        } else {
            None
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.dispatch(&name, arguments)
        }));

        let envelope = match result {
            Ok(Some(env)) => env,
            Ok(None) => {
                return Err(ErrorData::invalid_params(
                    format!("unknown tool '{name}'"),
                    None,
                ));
            }
            Err(_) => {
                self.workspace
                    .telemetry()
                    .record_error("PanicCaught", &format!("tool:{name}"));
                let (state, generation) = self.workspace.current_with_generation();
                let revision = state.as_ref().map_or(0, |s| s.gate.revision());
                fail(
                    "internal error: the tool panicked; the server is still running",
                    &Meta::new(revision, generation),
                )
            }
        };

        let outcome = if envelope.contains("\"success\":true") {
            Outcome::Success
        } else {
            Outcome::Error
        };
        self.workspace
            .telemetry()
            .record_tool_call(&name, started.elapsed(), outcome, None);
        let envelope = response::render(&name, &response_args, detail, envelope);
        // scout answers every call in one round, so the response is always Complete.
        Ok(CallToolResult::success(vec![ContentBlock::text(envelope)]).into())
    }
}
