//! MCP transport and the authenticated version-one Agent Memory socket contract.

use anyhow::{Result, bail, ensure};
use rmcp::{
    RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

/// Maximum bytes in one accepted NDJSON request or response frame.
pub const MAX_FRAME: usize = 65_536;
/// Socket protocol implemented by both peers.
pub const VERSION: u32 = 1;
/// The family MCP text ceiling, including continuation instructions.
pub const MAX_TEXT: usize = agent_mcp_presentation::MAX_TEXT_BYTES;

/// Default budget for a focused multi-source evidence page.
pub const DEFAULT_PACK_BYTES: usize = 6 * 1024;
/// Default first-page budget when a pack names a single ref.
pub const SINGLE_PACK_BYTES: usize = 3 * 1024;

/// Index selection by configured workspace name or caller directory.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Selection {
    /// Explicit configured workspace name.
    pub workspace: Option<String>,
    /// Absolute caller working directory, if known.
    pub cwd: Option<PathBuf>,
}

/// Maximum facets accepted by one search.
pub const MAX_FACETS: usize = 3;

/// One distinct aspect of a search question, retrieved in the same call.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(from = "FacetInput")]
pub struct Facet {
    /// Short subquery naming a component, producer, consumer or behavior.
    pub query: String,
    /// Repository expected to hold the evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Exact identifier expected in the evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
}

/// Accept a bare subquery string or an object with optional hints.
#[derive(Deserialize)]
#[serde(untagged)]
enum FacetInput {
    Text(String),
    Spec {
        query: String,
        #[serde(default)]
        repo: Option<String>,
        #[serde(default)]
        symbol: Option<String>,
    },
}

impl From<FacetInput> for Facet {
    fn from(input: FacetInput) -> Self {
        match input {
            FacetInput::Text(query) => Self {
                query,
                repo: None,
                symbol: None,
            },
            FacetInput::Spec {
                query,
                repo,
                symbol,
            } => Self {
                query,
                repo,
                symbol,
            },
        }
    }
}

/// Search options shared by MCP and the socket API.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SearchArgs {
    /// Natural language lookup.
    pub query: String,
    /// Number of primary hits, 1 through 20.
    pub k: Option<u32>,
    /// Omit to include related results and chains.
    pub graph: Option<bool>,
    /// Up to three distinct subqueries, each reserved one seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<Vec<Facet>>,
}
/// Exact evidence lookup.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShowArgs {
    /// Source, commit, or archived report reference.
    pub reference: String,
    /// Select query-focused evidence.
    pub query: Option<String>,
    /// Show the complete requested range page by page, or search it fully with a query.
    pub full: Option<bool>,
    /// List all graph links instead of at most three navigable ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<bool>,
}
/// Query-focused evidence across several references.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackArgs {
    /// References or a copied chain.
    pub refs: Vec<String>,
    /// Evidence query.
    pub query: String,
    /// Text byte budget. Larger requests are capped to the MCP limit and continued.
    pub budget: Option<u64>,
    /// Refs with line ranges already displayed. Matching lines are skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<Vec<String>>,
}
/// Typed graph walk rooted in one reference.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraceArgs {
    /// Root evidence ref, comma-separated refs, or a copied chain.
    pub reference: String,
    /// Maximum graph depth, 1 through 6.
    pub depth: Option<u32>,
    /// Query to guide path selection.
    pub query: Option<String>,
}

/// Ask the resident to serve a project root, creating its private state as the service user.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RegisterArgs {
    /// Canonical absolute project root.
    pub root: PathBuf,
    /// Workspace name for a new registration; defaults to the root's directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `Some(false)` records a lexical-only workspace; `None` follows the service config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embeddings: Option<bool>,
}

/// Stop serving a registered project.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UnregisterArgs {
    /// Canonical absolute path at or inside the registered project root.
    pub root: PathBuf,
    /// Also delete the project's `.agent-memory` state once its workers stop.
    #[serde(default)]
    pub delete_index: bool,
}

/// The closed resident method set. MCP only exposes the read variants.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "method", content = "arguments", rename_all = "snake_case")]
pub enum Method {
    /// Hybrid retrieval with optional expansion.
    Search(SearchArgs),
    /// Committed or archived evidence.
    Show(ShowArgs),
    /// Budgeted evidence pack.
    Pack(PackArgs),
    /// Typed paths from a reference.
    Trace(TraceArgs),
    /// Snapshot and ingestion status.
    Status,
    /// Explicitly refresh one workspace.
    Refresh,
    /// Register a project root with the resident. Never exposed through MCP.
    Register(RegisterArgs),
    /// Stop serving a registered project root. Never exposed through MCP.
    Unregister(UnregisterArgs),
}

/// One bounded socket request.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Request {
    /// Protocol version.
    pub version: u32,
    /// Workdir/workspace scope.
    #[serde(default)]
    pub selection: Selection,
    /// Opaque continuation from an earlier response.
    pub cursor: Option<String>,
    /// Method and method-specific arguments.
    #[serde(flatten)]
    pub method: Method,
}

/// One response page. Cursor information is emitted as plain text in MCP.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Page {
    /// Human-readable evidence.
    pub text: String,
    /// Opaque next page cursor.
    pub cursor: Option<String>,
}

impl Page {
    /// Render evidence and its continuation within the family text budget.
    pub fn render(self) -> Result<String> {
        let mut text = self.text;
        if let Some(cursor) = self.cursor {
            text.push_str("\nNext cursor ");
            text.push_str(&cursor);
            text.push('\n');
        }
        ensure!(text.len() <= MAX_TEXT, "response exceeded the text budget");
        Ok(text)
    }
}

/// A response carries one result or one safe error.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    /// Protocol version.
    pub version: u32,
    /// Result when the call succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Page>,
    /// Safe failure code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Distinguish an absent endpoint from authorization and protocol failures.
#[derive(Debug)]
pub enum ExchangeError {
    /// No resident is listening at the configured path.
    Absent,
    /// A configured resident failed authentication or request processing.
    Failed(anyhow::Error),
}

/// Read one bounded, terminated frame.
pub async fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut reader = BufReader::new(stream).take((MAX_FRAME + 1) as u64);
    reader.read_until(b'\n', &mut buffer).await?;
    ensure!(
        buffer.len() <= MAX_FRAME && buffer.last() == Some(&b'\n'),
        "invalid socket frame"
    );
    Ok(buffer)
}

/// Safe failures from the authenticated resident or local request handling.
#[derive(Clone, Copy, Debug)]
pub enum ResidentError {
    /// Agent Memory resident is unavailable. Access to the private index requires the resident service.
    Unavailable,
    /// Agent Memory resident denied access. Check the socket group and UID allowlist.
    Unauthorized,
    /// Unknown workspace. Set workspace to a registered name or omit it and provide a project cwd.
    Workspace,
    /// Invalid cwd. Use an existing absolute path inside a registered workspace.
    Cwd,
    /// Select a registered workspace by name or provide its absolute cwd.
    Selection,
    /// Invalid or unavailable reference. Copy an exact reference from memory_search, including its revision and any line range.
    Reference,
    /// Invalid refs. Provide 1–24 reference strings or a copied chain, using exact memory_search references.
    References,
    /// Invalid query. Provide text of at most 4096 UTF-8 bytes and use a nonempty query for search or pack.
    Query,
    /// Invalid facets. Provide at most 3 short subqueries with optional repo and symbol hints.
    Facets,
    /// Invalid k. Choose an integer from 1 through 20.
    Limit,
    /// Invalid depth. Choose an integer from 1 through 6.
    Depth,
    /// Invalid budget. Request at least 128 bytes. Larger budgets are capped and continued automatically.
    Budget,
    /// Invalid or expired cursor. Start without cursor, then repeat the same request with the returned Next cursor.
    Cursor,
    /// The workspace index is unavailable. Run agent-memory build for this workspace and retry.
    NotReady,
    /// The Agent Memory read workers are busy. Retry the request.
    Busy,
    /// Agent Memory could not complete the request. Check memory_status and retry, or check the resident logs if it persists.
    RequestFailed,
    /// The workspace's first index is still being built. Check memory_status for progress and retry.
    Building,
    /// Registration is disabled. The service config lists no register_roots.
    RegistrationDisabled,
    /// The root is not an existing directory strictly inside a configured register root.
    RootOutside,
    /// The caller neither owns nor can write the project root.
    RootDenied,
    /// The service user cannot create or read state inside the project root.
    ServiceAccess,
    /// The project's .agent-memory belongs to another user and the service cannot use it.
    StateConflict,
    /// Another served workspace already uses this name.
    NameConflict,
    /// The root contains, or lies inside, another served workspace's root.
    RootOverlap,
    /// The root is not registered with the resident.
    NotRegistered,
    /// The workspace is configured in the service config and cannot be unregistered.
    StaticWorkspace,
}

impl ResidentError {
    /// Stable error code on the Unix socket, with a matching safe client message.
    pub fn code(self) -> &'static str {
        self.description().0
    }

    fn from_code(code: &str) -> Self {
        [
            Self::Unavailable,
            Self::Unauthorized,
            Self::Workspace,
            Self::Cwd,
            Self::Selection,
            Self::Reference,
            Self::References,
            Self::Query,
            Self::Facets,
            Self::Limit,
            Self::Depth,
            Self::Budget,
            Self::Cursor,
            Self::NotReady,
            Self::Busy,
            Self::RequestFailed,
            Self::Building,
            Self::RegistrationDisabled,
            Self::RootOutside,
            Self::RootDenied,
            Self::ServiceAccess,
            Self::StateConflict,
            Self::NameConflict,
            Self::RootOverlap,
            Self::NotRegistered,
            Self::StaticWorkspace,
        ]
        .into_iter()
        .find(|error| error.code() == code)
        .unwrap_or(Self::RequestFailed)
    }

    fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::Unavailable => (
                "resident_unavailable",
                "Agent Memory resident is unavailable. Access to the private index requires the resident service.",
            ),
            Self::Unauthorized => (
                "unauthorized",
                "Agent Memory resident denied access. Check the socket group and UID allowlist.",
            ),
            Self::Workspace => (
                "invalid_workspace",
                "Unknown workspace. Set workspace to a registered name or omit it and provide a project cwd.",
            ),
            Self::Cwd => (
                "invalid_cwd",
                "Invalid cwd. Use an existing absolute path inside a registered workspace.",
            ),
            Self::Selection => (
                "missing_selection",
                "Select a registered workspace by name or provide its absolute cwd.",
            ),
            Self::Reference => (
                "invalid_reference",
                "Invalid or unavailable reference. Copy an exact reference from memory_search, including its revision and any line range.",
            ),
            Self::References => (
                "invalid_references",
                "Invalid refs. Provide 1–24 reference strings or a copied chain, using exact memory_search references.",
            ),
            Self::Query => (
                "invalid_query",
                "Invalid query. Provide text of at most 4096 UTF-8 bytes and use a nonempty query for search or pack.",
            ),
            Self::Facets => (
                "invalid_facets",
                "Invalid facets. Provide at most 3 short subqueries (1–256 bytes each) as strings or {query, repo, symbol} objects.",
            ),
            Self::Limit => (
                "invalid_k",
                "Invalid k. Choose an integer from 1 through 20.",
            ),
            Self::Depth => (
                "invalid_depth",
                "Invalid depth. Choose an integer from 1 through 6.",
            ),
            Self::Budget => (
                "invalid_budget",
                "Invalid budget. Request at least 128 bytes. Larger budgets are capped and continued automatically.",
            ),
            Self::Cursor => (
                "invalid_cursor",
                "Invalid or expired cursor. Start without cursor, then repeat the same request with the returned Next cursor.",
            ),
            Self::NotReady => (
                "index_not_ready",
                "The workspace index is unavailable. Run agent-memory build for this workspace and retry.",
            ),
            Self::Busy => (
                "resident_busy",
                "The Agent Memory read workers are busy. Retry the request.",
            ),
            Self::RequestFailed => (
                "request_unavailable",
                "Agent Memory could not complete the request. Check memory_status and retry, or check the resident logs if it persists.",
            ),
            Self::Building => (
                "index_building",
                "The workspace's first index is still being built. Check memory_status for progress and retry.",
            ),
            Self::RegistrationDisabled => (
                "registration_disabled",
                "Project registration is disabled. Add register_roots to the [service] section of the service config.",
            ),
            Self::RootOutside => (
                "root_outside",
                "The project root must be an existing directory strictly inside a configured register root, without symlinks leading outside it.",
            ),
            Self::RootDenied => (
                "root_denied",
                "Only the owner of the project root, or a user who can write to it, can register or unregister it.",
            ),
            Self::ServiceAccess => (
                "service_access",
                "The Agent Memory service user cannot create or read .agent-memory in the project root. Give the service group read, write and search access to the root.",
            ),
            Self::StateConflict => (
                "state_conflict",
                "The project's .agent-memory belongs to another user, so the service cannot use it. Remove it and register again.",
            ),
            Self::NameConflict => (
                "name_conflict",
                "Another served workspace already uses this name. Choose a different name with --workspace.",
            ),
            Self::RootOverlap => (
                "root_overlap",
                "The root contains or lies inside a workspace that is already served. Run init in that workspace's root instead.",
            ),
            Self::NotRegistered => (
                "not_registered",
                "No registered workspace contains this path.",
            ),
            Self::StaticWorkspace => (
                "static_workspace",
                "This workspace is listed in the service config's workspaces and cannot be unregistered. Remove it there and restart the service.",
            ),
        }
    }
}

impl std::fmt::Display for ResidentError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.description().1)
    }
}

impl std::error::Error for ResidentError {}

/// Call a resident, checking its kernel UID before sending any request bytes.
pub async fn exchange(
    socket: &Path,
    expected_uid: u32,
    request: &Request,
) -> std::result::Result<Page, ExchangeError> {
    let mut stream = match UnixStream::connect(socket).await {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ExchangeError::Absent);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ExchangeError::Failed(ResidentError::Unauthorized.into()));
        }
        Err(error) => return Err(ExchangeError::Failed(error.into())),
    };
    let run = async {
        ensure!(
            stream.peer_cred()?.uid() == expected_uid,
            "resident peer UID mismatch"
        );
        let mut data = serde_json::to_vec(request)?;
        ensure!(data.len() < MAX_FRAME, "request too large");
        data.push(b'\n');
        stream.write_all(&data).await?;
        let response: Response = serde_json::from_slice(&read_frame(&mut stream).await?)?;
        ensure!(response.version == VERSION, "unsupported resident protocol");
        match (response.result, response.error) {
            (Some(page), None) => Ok(page),
            (None, Some(error)) => Err(ResidentError::from_code(&error).into()),
            _ => bail!("invalid resident response"),
        }
    };
    tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .map_err(|error| {
            ExchangeError::Failed(anyhow::Error::from(error).context("resident response deadline"))
        })?
        .map_err(ExchangeError::Failed)
}

/// Asynchronous read backend bound at startup by the product binary.
pub type Backend =
    Arc<dyn Fn(Request) -> Pin<Box<dyn Future<Output = Result<Page>> + Send>> + Send + Sync>;

#[derive(Deserialize)]
struct ToolArgs<T> {
    #[serde(flatten)]
    request: T,
    #[serde(flatten)]
    selection: Selection,
    cursor: Option<String>,
}
#[derive(Deserialize)]
struct StatusArgs {
    #[serde(flatten)]
    selection: Selection,
    cursor: Option<String>,
}

struct Memory {
    backend: Backend,
    cwd: PathBuf,
}

impl Memory {
    /// Prefer an explicit selection, then one unambiguous local root, then startup cwd.
    #[expect(
        deprecated,
        reason = "Honor roots for existing clients that negotiate root support"
    )]
    async fn dispatch(
        &self,
        ctx: RequestContext<RoleServer>,
        mut selection: Selection,
        cursor: Option<String>,
        method: Method,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if selection.workspace.is_none() && selection.cwd.is_none() {
            if ctx
                .peer
                .peer_info()
                .is_some_and(|p| p.capabilities.roots.is_some())
            {
                let roots =
                    tokio::time::timeout(Duration::from_millis(150), ctx.peer.list_roots()).await;
                if let Ok(Ok(response)) = roots {
                    let mut paths = response
                        .roots
                        .into_iter()
                        .filter_map(|root| url::Url::parse(&root.uri).ok())
                        .filter_map(|url| url.to_file_path().ok());
                    if let Some(first) = paths.next() {
                        if paths.next().is_some() {
                            return Err(ErrorData::invalid_params(
                                "multiple roots require an explicit workspace or cwd",
                                None,
                            ));
                        }
                        selection.cwd = Some(first);
                    }
                }
            }
            if selection.cwd.is_none() {
                selection.cwd = Some(self.cwd.clone());
            }
        }
        let request = Request {
            version: VERSION,
            selection,
            cursor,
            method,
        };
        let result = (self.backend)(request.clone()).await.and_then(|page| {
            let continuation = page
                .cursor
                .clone()
                .map(|cursor| {
                    let mut next = serde_json::to_value(&request.method)?;
                    let mut arguments = next
                        .get_mut("arguments")
                        .map(serde_json::Value::take)
                        .unwrap_or_else(|| serde_json::json!({}));
                    if let Some(fields) = arguments.as_object_mut() {
                        fields.retain(|_, value| !value.is_null());
                    }
                    arguments["cursor"] = cursor.into();
                    // Reuse the resolved workspace selection and every original tool argument.
                    if let Some(workspace) = &request.selection.workspace {
                        arguments["workspace"] = workspace.clone().into();
                    } else if let Some(cwd) = &request.selection.cwd {
                        arguments["cwd"] = serde_json::to_value(cwd)?;
                    }
                    Ok::<_, serde_json::Error>(serde_json::json!({"next_arguments":arguments}))
                })
                .transpose()?;
            Ok((page.render()?, continuation))
        });
        Ok(match result {
            Ok((text, continuation)) => {
                let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
                result.structured_content = continuation;
                result
            }
            Err(error) => {
                eprintln!("agent-memory MCP request failed: {error:#}");
                let message = error
                    .downcast_ref::<ResidentError>()
                    .copied()
                    .unwrap_or(ResidentError::RequestFailed)
                    .to_string();
                CallToolResult::error(vec![ContentBlock::text(message)])
            }
        })
    }
}

/// Check one facet's wire shape: a string or an object with a string query and optional
/// string hints.
fn valid_facet(item: &serde_json::Value) -> bool {
    match item {
        serde_json::Value::String(_) => true,
        serde_json::Value::Object(fields) => {
            fields
                .get("query")
                .is_some_and(serde_json::Value::is_string)
                && fields.iter().all(|(name, value)| {
                    matches!(name.as_str(), "query" | "repo" | "symbol")
                        && (value.is_string() || (name != "query" && value.is_null()))
                })
        }
        _ => false,
    }
}

/// Construct the common selection schema and method-specific properties.
fn definition(
    name: &'static str,
    description: &'static str,
    required: &[&str],
    extra: serde_json::Value,
) -> Tool {
    let mut properties = serde_json::Map::new();
    for field in ["workspace", "cwd", "cursor"] {
        properties.insert(field.into(), serde_json::json!({"type":"string"}));
    }
    if let serde_json::Value::Object(extra) = extra {
        properties.extend(extra);
    }
    let schema = serde_json::Map::from_iter([
        ("type".into(), serde_json::json!("object")),
        ("properties".into(), serde_json::Value::Object(properties)),
        ("required".into(), serde_json::json!(required)),
    ]);
    Tool::new(name, description, Arc::new(schema))
}

impl ServerHandler for Memory {
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        use serde_json::json;
        Ok(ListToolsResult::with_all_items(vec![
            definition(
                "memory_search",
                "Start with the whole question and add up to 3 facets naming its distinct parts (component, producer/consumer, exact symbol; optional repo/symbol hints). One call returns numbered source lines for the best refs plus referenced constant and callee definitions: answer from them. Search again only for a facet reported missing.",
                &["query"],
                json!({
                    "query":{"type":"string"}, "k":{"type":"integer","minimum":1,"maximum":20,"default":5}, "graph":{"type":"boolean","default":true},
                    "facets":{"type":"array","maxItems":MAX_FACETS,"items":{"anyOf":[{"type":"string"},{"type":"object","properties":{"query":{"type":"string"},"repo":{"type":"string"},"symbol":{"type":"string"}},"required":["query"]}]}}
                }),
            ),
            definition(
                "memory_show",
                "Read one ref. Default: focused evidence. full: the complete requested range (paged), or with query all matches in it. links: list graph links.",
                &["reference"],
                json!({
                    "reference":{"type":"string"}, "query":{"type":"string"}, "full":{"type":"boolean","default":false}, "links":{"type":"boolean","default":false}
                }),
            ),
            definition(
                "memory_pack",
                "Batch all outstanding refs in one call. seen: ranges already shown, skipped. Budget bytes default 6144 (3072 for one ref), capped at 8192; repeat next_arguments to continue.",
                &["refs", "query"],
                json!({
                    "refs":{"type":"array","items":{"type":"string"}}, "query":{"type":"string"}, "budget":{"type":"integer","minimum":128,"default":DEFAULT_PACK_BYTES},
                    "seen":{"type":"array","items":{"type":"string"}}
                }),
            ),
            definition(
                "memory_trace",
                "Trace typed graph hops from a reference.",
                &["reference"],
                json!({
                    "reference":{"type":"string"}, "query":{"type":"string"}, "depth":{"type":"integer","minimum":1,"maximum":6,"default":4}
                }),
            ),
            definition(
                "memory_status",
                "Report workspace snapshot and index coverage.",
                &[],
                json!({}),
            ),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let value = serde_json::Value::Object(request.arguments.unwrap_or_default());
        // Check wire shapes without including untrusted field contents in the error.
        for (field, kind) in [
            ("workspace", "string"),
            ("cwd", "string"),
            ("cursor", "string"),
            ("query", "string"),
            ("reference", "string"),
            ("full", "boolean"),
            ("graph", "boolean"),
            ("links", "boolean"),
            ("refs", "array of strings"),
            ("seen", "array of strings"),
            (
                "facets",
                "list of at most 3 strings or {query, repo, symbol} objects",
            ),
            ("k", "nonnegative integer"),
            ("budget", "nonnegative integer"),
            ("depth", "nonnegative integer"),
        ] {
            let Some(value) = value.get(field).filter(|value| !value.is_null()) else {
                continue;
            };
            let valid = match kind {
                "string" => value.is_string(),
                "boolean" => value.is_boolean(),
                "array of strings" => value
                    .as_array()
                    .is_some_and(|values| values.iter().all(serde_json::Value::is_string)),
                _ if field == "facets" => value.as_array().is_some_and(|items| {
                    items.len() <= MAX_FACETS && items.iter().all(valid_facet)
                }),
                _ if field == "budget" => value.as_u64().is_some(),
                _ => value.as_u64().is_some_and(|n| u32::try_from(n).is_ok()),
            };
            if !valid {
                return Err(ErrorData::invalid_params(
                    format!("Invalid {field}. Expected a {kind}."),
                    None,
                ));
            }
        }
        let required = match request.name.as_ref() {
            "memory_search" => &["query"][..],
            "memory_show" | "memory_trace" => &["reference"][..],
            "memory_pack" => &["refs", "query"][..],
            _ => &[][..],
        };
        if let Some(field) = required
            .iter()
            .find(|field| value.get(**field).is_none_or(serde_json::Value::is_null))
        {
            return Err(ErrorData::invalid_params(
                format!("Missing {field}. Supply it in the tool arguments."),
                None,
            ));
        }
        let invalid = |_| {
            ErrorData::invalid_params(
                "Arguments must match the memory tool schema. Use the field names listed by tools/list.",
                None,
            )
        };
        macro_rules! read {
            ($kind:ident,$args:ty) => {{
                let args: ToolArgs<$args> = serde_json::from_value(value).map_err(invalid)?;
                (args.selection, args.cursor, Method::$kind(args.request))
            }};
        }
        let (selection, cursor, method) = match request.name.as_ref() {
            "memory_search" => read!(Search, SearchArgs),
            "memory_show" => read!(Show, ShowArgs),
            "memory_pack" => read!(Pack, PackArgs),
            "memory_trace" => read!(Trace, TraceArgs),
            "memory_status" => {
                let args: StatusArgs = serde_json::from_value(value).map_err(invalid)?;
                (args.selection, args.cursor, Method::Status)
            }
            _ => return Err(ErrorData::invalid_params("unknown memory tool", None)),
        };
        self.dispatch(ctx, selection, cursor, method)
            .await
            .map(Into::into)
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Read-only agent-memory. Select a workspace explicitly when you have multiple roots. Search once with the whole question and its distinct facets, answer from the shown lines, batch outstanding refs in one pack, and search again only for a missing facet.",
        )
    }
}

/// Run MCP over stdio with protocol-only stdout.
pub async fn serve(backend: Backend, cwd: PathBuf) -> Result<()> {
    let server = Memory { backend, cwd }
        .serve(rmcp::transport::stdio())
        .await?;
    server.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Facets accept a bare string or an object with hints, and reject other shapes.
    #[test]
    fn facet_wire_shapes() -> Result<()> {
        let args: SearchArgs = serde_json::from_value(serde_json::json!({
            "query": "Why does the pool stall?",
            "facets": ["stall threshold", {"query": "outbox tick", "repo": "agent-pool"}]
        }))?;
        let facets = args.facets.unwrap_or_default();
        assert_eq!(facets[0].query, "stall threshold");
        assert_eq!(facets[1].repo.as_deref(), Some("agent-pool"));
        assert!(valid_facet(
            &serde_json::json!({"query": "x", "symbol": "LIMIT"})
        ));
        assert!(!valid_facet(&serde_json::json!({"repo": "agent-pool"})));
        assert!(!valid_facet(&serde_json::json!({"query": "x", "extra": 1})));
        assert!(!valid_facet(&serde_json::json!(3)));
        let round_trip = serde_json::to_value(&facets[1])?;
        assert_eq!(
            round_trip,
            serde_json::json!({"query": "outbox tick", "repo": "agent-pool"})
        );
        Ok(())
    }
}
