use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::agent::tools::base::{Tool, ToolExposure, ToolResult};
use crate::config::schema::{MCP_ALL_TOOLS, McpServerConfig, McpTransportType};
use http::HeaderName;
use rmcp::model::{CallToolRequestParams, CallToolResult, RawContent, Tool as McpToolDef};
use rmcp::service::ServiceError;
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::{Peer, RoleClient, ServiceExt};
use std::collections::HashSet;
use std::time::Duration;

pub mod mcp_file_ref;
pub mod mcp_presets_api;

use mcp_file_ref::{FileRefResolver, has_file_reference};

/// Return the single non-null branch for nullable unions.
fn extract_nullable_branch(options: Value) -> Option<(Value, bool)> {
    if !options.is_array() {
        return None;
    }
    let mut non_null: Vec<Value> = Vec::new();
    let mut saw_null = false;
    for option in options.as_array().unwrap() {
        if !option.is_object() {
            return None;
        }
        if let Some(type_value) = option.get("type")
            && let Some(type_str) = type_value.as_str()
            && type_str == "null"
        {
            saw_null = true;
            continue;
        }
        non_null.push(option.clone());
    }
    if saw_null && non_null.len() == 1 {
        return Some((non_null[0].clone(), true));
    }
    None
}

/// Resolve a local JSON Schema `$ref` against collected `$defs` / `definitions`.
fn resolve_local_ref<'a>(ref_str: &str, defs: &'a Map<String, Value>) -> Option<&'a Value> {
    for prefix in ["#/$defs/", "#/definitions/"] {
        if let Some(name) = ref_str.strip_prefix(prefix) {
            return defs.get(name);
        }
    }
    None
}

/// Collect `$defs` / `definitions` from anywhere in the schema.
///
/// Some MCP/OpenAPI generators nest `$defs` on inner objects while still emitting
/// root-absolute refs like `#/$defs/Name` (EMS `saveEvent` does this).
fn collect_schema_defs(value: &Value, defs: &mut Map<String, Value>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_schema_defs(item, defs);
            }
        }
        Value::Object(obj) => {
            for key in ["$defs", "definitions"] {
                if let Some(Value::Object(d)) = obj.get(key) {
                    for (k, v) in d {
                        defs.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }
            for v in obj.values() {
                collect_schema_defs(v, defs);
            }
        }
        _ => {}
    }
}

/// Inline local `$ref`s so providers that reject `$defs` (e.g. Moonshot) accept the schema.
fn inline_json_schema_refs(schema: &Value) -> Value {
    let mut defs = Map::new();
    collect_schema_defs(schema, &mut defs);

    let mut visiting = HashSet::new();
    let mut result = inline_refs_node(schema, &defs, &mut visiting);
    if let Some(obj) = result.as_object_mut() {
        obj.remove("$defs");
        obj.remove("definitions");
    }
    result
}

fn inline_refs_node(
    value: &Value,
    defs: &Map<String, Value>,
    visiting: &mut HashSet<String>,
) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| inline_refs_node(item, defs, visiting))
                .collect(),
        ),
        Value::Object(obj) => {
            if let Some(Value::String(ref_str)) = obj.get("$ref") {
                if visiting.contains(ref_str) {
                    return json!({"type": "object", "properties": {}});
                }
                if let Some(resolved) = resolve_local_ref(ref_str, defs) {
                    visiting.insert(ref_str.clone());
                    let mut inlined = inline_refs_node(resolved, defs, visiting);
                    visiting.remove(ref_str);

                    if let Some(inlined_obj) = inlined.as_object_mut() {
                        for (k, v) in obj {
                            if k == "$ref" {
                                continue;
                            }
                            inlined_obj.insert(k.clone(), inline_refs_node(v, defs, visiting));
                        }
                    }
                    return inlined;
                }
                // Unresolvable $ref — drop it so strict providers (Moonshot) don't 400.
                log::warn!("Unresolved JSON Schema $ref in MCP tool parameters: {ref_str}");
                let mut out = Map::new();
                out.insert("type".to_string(), json!("object"));
                out.insert("properties".to_string(), json!({}));
                for (k, v) in obj {
                    if k == "$ref" {
                        continue;
                    }
                    out.insert(k.clone(), inline_refs_node(v, defs, visiting));
                }
                return Value::Object(out);
            }

            let mut out = Map::new();
            for (k, v) in obj {
                if k == "$defs" || k == "definitions" {
                    continue;
                }
                out.insert(k.clone(), inline_refs_node(v, defs, visiting));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Normalize only nullable JSON Schema patterns for tool definitions.
///
/// Mirrors the Python helper `_normalize_schema_for_openai`:
/// - Non-object input → `{"type":"object","properties":{}}`
/// - `"type": ["T","null"]` → `"type":"T", "nullable":true`
/// - `anyOf`/`oneOf` with a single non-null branch → merged + `"nullable":true`
/// - Local `$ref` / `$defs` are inlined (Moonshot and similar reject `$defs`)
/// - `properties` and `items` are recursively normalized
/// - Object schemas always have `"properties"` and `"required"` keys
fn normalize_schema_for_openai(schema: &Value) -> Value {
    let inlined = inline_json_schema_refs(schema);
    normalize_schema_for_openai_inner(&inlined)
}

fn normalize_schema_for_openai_inner(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return json!({"type": "object", "properties": {}});
    };

    let mut normalized = obj.clone();

    // Expand nullable type arrays: ["string","null"] → type:"string", nullable:true
    if let Some(raw_type) = normalized.get("type").cloned()
        && let Some(type_arr) = raw_type.as_array()
    {
        let non_null: Vec<&Value> = type_arr
            .iter()
            .filter(|t| t.as_str() != Some("null"))
            .collect();
        let saw_null = type_arr.iter().any(|t| t.as_str() == Some("null"));
        if saw_null && non_null.len() == 1 {
            normalized.insert("type".to_string(), non_null[0].clone());
            normalized.insert("nullable".to_string(), Value::Bool(true));
        }
    }

    // Flatten nullable oneOf/anyOf unions
    'outer: for key in ["oneOf", "anyOf"] {
        if let Some(options) = normalized.get(key).cloned()
            && let Some((branch, _)) = extract_nullable_branch(options)
        {
            normalized.remove(key);
            if let Some(branch_obj) = branch.as_object() {
                for (k, v) in branch_obj {
                    normalized.insert(k.clone(), v.clone());
                }
            }
            normalized.insert("nullable".to_string(), Value::Bool(true));
            break 'outer;
        }
    }

    // Recursively normalize each property schema
    if let Some(props) = normalized.get("properties").cloned()
        && let Some(props_obj) = props.as_object()
    {
        let new_props: Map<String, Value> = props_obj
            .iter()
            .map(|(name, prop)| {
                let v = if prop.is_object() {
                    normalize_schema_for_openai_inner(prop)
                } else {
                    prop.clone()
                };
                (name.clone(), v)
            })
            .collect();
        normalized.insert("properties".to_string(), Value::Object(new_props));
    }

    // Recursively normalize items schema
    if let Some(items) = normalized.get("items").cloned()
        && items.is_object()
    {
        normalized.insert(
            "items".to_string(),
            normalize_schema_for_openai_inner(&items),
        );
    }

    // Recursively normalize composition / additionalProperties schemas
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(options)) = normalized.get(key).cloned() {
            let normalized_options: Vec<Value> = options
                .iter()
                .map(|opt| {
                    if opt.is_object() {
                        normalize_schema_for_openai_inner(opt)
                    } else {
                        opt.clone()
                    }
                })
                .collect();
            normalized.insert(key.to_string(), Value::Array(normalized_options));
        }
    }
    if let Some(additional) = normalized.get("additionalProperties").cloned()
        && additional.is_object()
    {
        normalized.insert(
            "additionalProperties".to_string(),
            normalize_schema_for_openai_inner(&additional),
        );
    }

    // Non-object schemas are returned without the extra defaults
    if normalized.get("type").and_then(|t| t.as_str()) != Some("object") {
        return Value::Object(normalized);
    }

    // Object schemas must always carry properties and required
    normalized
        .entry("properties".to_string())
        .or_insert_with(|| json!({}));
    normalized
        .entry("required".to_string())
        .or_insert_with(|| json!([]));

    Value::Object(normalized)
}

// ── MCP client connection ─────────────────────────────────────────────────────

/// Error returned by [`connect_mcp_server`].
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ConnectMcpError {
    /// No transport type could be determined from the config.
    UnknownTransport,
    /// Spawning the stdio subprocess failed.
    Io(std::io::Error),
    /// The MCP handshake with the server failed.
    Handshake(rmcp::service::ClientInitializeError),
    /// A header name in the config is invalid.
    InvalidHeader(String),
}

impl std::fmt::Display for ConnectMcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownTransport => write!(f, "could not determine MCP transport type"),
            Self::Io(e) => write!(f, "stdio spawn error: {e}"),
            Self::Handshake(e) => write!(f, "MCP handshake failed: {e}"),
            Self::InvalidHeader(h) => write!(f, "invalid header name: {h}"),
        }
    }
}

impl std::error::Error for ConnectMcpError {}

/// A live MCP client session.
///
/// Holds both the [`Peer`] used to call tools and the underlying
/// [`rmcp::service::RunningService`] that drives the connection.
/// Dropping this value closes the connection.
pub struct McpClient {
    pub peer: Peer<RoleClient>,
    _service: rmcp::service::RunningService<RoleClient, ()>,
}

/// Connect to an MCP server described by `config`.
///
/// Selects the transport based on `config.transport_type`, auto-detecting when
/// `None`:
/// - command non-empty → [`McpTransportType::Stdio`]
/// - url non-empty     → [`McpTransportType::StreamableHttp`]
///
/// Returns a [`McpClient`] whose `peer` field can be passed directly to
/// [`MCPToolWrapper::new`].
pub async fn connect_mcp_server(config: &McpServerConfig) -> Result<McpClient, ConnectMcpError> {
    let transport_type = config
        .transport_type
        .as_ref()
        .cloned()
        .or({
            if !config.command.is_empty() {
                Some(McpTransportType::Stdio)
            } else if !config.url.is_empty() {
                Some(McpTransportType::StreamableHttp)
            } else {
                None
            }
        })
        .ok_or(ConnectMcpError::UnknownTransport)?;

    match transport_type {
        McpTransportType::Stdio => connect_stdio(config).await,
        McpTransportType::Sse | McpTransportType::StreamableHttp => connect_http(config).await,
    }
}

/// Resolve `command` to the executable that will actually be spawned.
///
/// `Command::new("npx")` on Windows only tries `npx.exe`, so shims such as `npx.cmd`
/// are reported as "program not found". `which` honors `PATHEXT`, so it finds them.
/// Falls back to the command as written (e.g. relative paths, or genuinely missing
/// programs, which then fail at spawn with the usual error).
fn resolve_stdio_command(command: &str) -> std::ffi::OsString {
    which::which(command)
        .map(std::path::PathBuf::into_os_string)
        .unwrap_or_else(|_| command.into())
}

async fn connect_stdio(config: &McpServerConfig) -> Result<McpClient, ConnectMcpError> {
    let mut cmd = tokio::process::Command::new(resolve_stdio_command(&config.command));
    cmd.args(&config.args);
    for (k, v) in &config.env {
        cmd.env(k, v);
    }

    let transport = TokioChildProcess::new(cmd).map_err(ConnectMcpError::Io)?;
    let service = ().serve(transport).await.map_err(ConnectMcpError::Handshake)?;
    Ok(McpClient {
        peer: service.peer().clone(),
        _service: service,
    })
}

/// Build the HTTP transport settings for `config`: URL, auth and custom headers.
///
/// Stateless servers are accepted. The MCP spec lets a server decline to hand out a
/// session id, and some hosted servers do (Firecrawl's keyless endpoint, for one).
/// Requiring one made the handshake fail with "Missing session id in HTTP response".
#[allow(clippy::result_large_err)]
fn http_transport_config(
    config: &McpServerConfig,
) -> Result<StreamableHttpClientTransportConfig, ConnectMcpError> {
    let mut transport_config = StreamableHttpClientTransportConfig::with_uri(config.url.as_str())
        .reinit_on_expired_session(true);

    // `Authorization` must go through the dedicated `auth_header` field so that
    // rmcp includes it on every request (including the initial handshake).
    // All other headers are forwarded as `custom_headers`.
    let mut custom_headers = std::collections::HashMap::new();
    for (name, value) in &config.headers {
        if name.eq_ignore_ascii_case("authorization") {
            transport_config = transport_config.auth_header(value.clone());
        } else {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ConnectMcpError::InvalidHeader(name.clone()))?;
            let header_value = http::HeaderValue::from_str(value)
                .map_err(|_| ConnectMcpError::InvalidHeader(name.clone()))?;
            custom_headers.insert(header_name, header_value);
        }
    }
    if !custom_headers.is_empty() {
        transport_config = transport_config.custom_headers(custom_headers);
    }

    transport_config.allow_stateless = true;
    Ok(transport_config)
}

async fn connect_http(config: &McpServerConfig) -> Result<McpClient, ConnectMcpError> {
    let transport_config = http_transport_config(config)?;
    let transport = StreamableHttpClientTransport::from_config(transport_config);
    let service = ().serve(transport).await.map_err(ConnectMcpError::Handshake)?;
    Ok(McpClient {
        peer: service.peer().clone(),
        _service: service,
    })
}

/// Keeps the MCP session alive while [`MCPToolWrapper`] values are in use.
///
/// Dropping [`LoadedMcpTools`] closes the connection — keep it in scope until
/// the runner (or any holder of the tool boxes) is finished.
pub struct LoadedMcpTools {
    pub client: McpClient,
    pub tools: Vec<Box<dyn Tool>>,
}

/// Result of connecting a batch of MCP servers, each on its own: the ones that came up
/// and the ones that did not, with why. One server failing never affects the others.
pub struct McpConnectBatch {
    pub connected: Vec<(String, LoadedMcpTools)>,
    pub failed: Vec<(String, LoadMcpToolsError)>,
}

/// Connect every server in `servers` (`name, config`) concurrently, so a slow or broken
/// server does not hold up or take down the rest. Both lists keep the input order.
pub async fn connect_mcp_servers_independently(
    servers: Vec<(String, McpServerConfig)>,
    file_refs: Option<FileRefResolver>,
) -> McpConnectBatch {
    let attempts = servers.into_iter().map(|(name, config)| {
        let file_refs = file_refs.clone();
        async move {
            let result = load_mcp_tools_with_file_refs(&config, &name, file_refs).await;
            (name, result)
        }
    });
    let mut batch = McpConnectBatch {
        connected: Vec::new(),
        failed: Vec::new(),
    };
    for (name, result) in futures::future::join_all(attempts).await {
        match result {
            Ok(loaded) => batch.connected.push((name, loaded)),
            Err(error) => batch.failed.push((name, error)),
        }
    }
    batch
}

/// Failure to connect or list tools when building [`LoadedMcpTools`].
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum LoadMcpToolsError {
    Connect(ConnectMcpError),
    ListTools(ServiceError),
}

impl std::fmt::Display for LoadMcpToolsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "{e}"),
            Self::ListTools(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LoadMcpToolsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(e) => Some(e),
            Self::ListTools(e) => Some(e),
        }
    }
}

/// Connect using `config`, list tools from the server, and wrap each in [`MCPToolWrapper`].
///
/// `server_name` is the prefix passed to [`MCPToolWrapper::new`] (`mcp_{server_name}_{tool}`).
/// Per-tool timeouts use [`McpServerConfig::tool_timeout`] (seconds).
pub async fn load_mcp_tools_from_config(
    config: &McpServerConfig,
    server_name: &str,
) -> Result<LoadedMcpTools, LoadMcpToolsError> {
    load_mcp_tools_with_file_refs(config, server_name, None).await
}

/// Same as [`load_mcp_tools_from_config`], but every wrapped tool can expand
/// `file://` / `$file` arguments through `file_refs`.
///
/// Pass the resolver built from the agent's workspace scope so file references
/// obey the same sandbox as the filesystem tools. `None` disables expansion.
pub async fn load_mcp_tools_with_file_refs(
    config: &McpServerConfig,
    server_name: &str,
    file_refs: Option<FileRefResolver>,
) -> Result<LoadedMcpTools, LoadMcpToolsError> {
    let client = connect_mcp_server(config)
        .await
        .map_err(LoadMcpToolsError::Connect)?;
    let tools_result = client
        .peer
        .list_tools(None)
        .await
        .map_err(LoadMcpToolsError::ListTools)?;
    let timeout = Duration::from_secs(u64::from(config.tool_timeout));
    let peer = client.peer.clone();
    let tools: Vec<Box<dyn Tool>> = tools_result
        .tools
        .iter()
        .map(|tool_def| {
            Box::new(
                MCPToolWrapper::with_file_refs(
                    peer.clone(),
                    server_name,
                    tool_def,
                    timeout,
                    file_refs.clone(),
                )
                .with_exposure(config.exposure),
            ) as Box<dyn Tool>
        })
        .collect();
    Ok(LoadedMcpTools { client, tools })
}

/// Replaces every character outside `[A-Za-z0-9_-]` with `_`, so the segment is safe inside a
/// tool name sent to OpenAI-compatible providers (`^[a-zA-Z0-9_-]+$`).
pub fn sanitize_tool_name_segment(segment: &str) -> String {
    segment
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Longest tool name OpenAI-compatible providers accept.
pub const MAX_TOOL_NAME_LENGTH: usize = 64;

/// Number of hexadecimal digits of the hash suffix of a truncated tool name.
const TRUNCATION_HASH_DIGITS: usize = 8;

/// FNV-1a 32-bit hash. Unlike `std`'s hashers it is specified, so it yields the same value on
/// every build and the truncated tool names stay stable across restarts and upgrades.
fn stable_hash(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// Shortens an already sanitised `name` (ASCII only) to [`MAX_TOOL_NAME_LENGTH`]. A name that
/// fits is returned unchanged; a longer one keeps its leading characters and ends with
/// `_{hash}` of the full name, so two long names sharing a prefix stay distinct.
fn truncate_tool_name(name: String) -> String {
    if name.len() <= MAX_TOOL_NAME_LENGTH {
        return name;
    }
    let suffix = format!(
        "_{:0width$x}",
        stable_hash(&name),
        width = TRUNCATION_HASH_DIGITS
    );
    let kept = MAX_TOOL_NAME_LENGTH - suffix.len();
    format!("{}{suffix}", &name[..kept])
}

/// The name an MCP tool is registered under: `mcp_{server_name}_{tool_name}`, with both
/// parts sanitised by [`sanitize_tool_name_segment`] and the result limited to
/// [`MAX_TOOL_NAME_LENGTH`] characters by [`truncate_tool_name`].
pub fn wrapped_mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    truncate_tool_name(format!(
        "mcp_{}_{}",
        sanitize_tool_name_segment(server_name),
        sanitize_tool_name_segment(tool_name)
    ))
}

/// Whether one `enabledTools` entry of `server_name` enables the tool registered as
/// `wrapped_tool_name`: the entry is `*`, the wrapped name, or the server's own (raw) name
/// for the tool.
fn enabled_tools_entry_matches(entry: &str, server_name: &str, wrapped_tool_name: &str) -> bool {
    entry == MCP_ALL_TOOLS
        || entry == wrapped_tool_name
        || wrapped_mcp_tool_name(server_name, entry) == wrapped_tool_name
}

/// Whether `server_name`'s `enabledTools` enables the tool registered as
/// `wrapped_tool_name`. `["*"]` enables every tool and `[]` none; other entries name tools
/// raw (`list_new`) or wrapped (`mcp_cms_list_new`).
pub fn is_mcp_tool_enabled(
    enabled_tools: &[String],
    server_name: &str,
    wrapped_tool_name: &str,
) -> bool {
    enabled_tools
        .iter()
        .any(|entry| enabled_tools_entry_matches(entry, server_name, wrapped_tool_name))
}

/// The `enabledTools` entries of `server_name` that enable none of the server's tools
/// (`wrapped_tool_names`), e.g. typos or tools the server no longer has. `*` always
/// matches, so it is never reported.
pub fn unmatched_enabled_tools<'a>(
    enabled_tools: &'a [String],
    server_name: &str,
    wrapped_tool_names: &[String],
) -> Vec<&'a str> {
    enabled_tools
        .iter()
        .filter(|entry| {
            entry.as_str() != MCP_ALL_TOOLS
                && !wrapped_tool_names
                    .iter()
                    .any(|name| enabled_tools_entry_matches(entry, server_name, name))
        })
        .map(String::as_str)
        .collect()
}

pub struct MCPToolWrapper {
    session: Peer<RoleClient>,
    original_name: String,
    name: String,
    description: String,
    parameters: Value,
    tool_timeout: Duration,
    /// Expands `file://` / `$file` arguments just before dispatch. `None`
    /// disables the feature, in which case sentinels are sent through verbatim.
    file_refs: Option<FileRefResolver>,
    /// The configured server name, kept because it cannot be parsed back out of
    /// `mcp_{server}_{tool}` (server names may contain `_`).
    server_name: String,
    /// From the server's `exposure` setting; `Direct` unless configured otherwise.
    exposure: ToolExposure,
}

impl MCPToolWrapper {
    pub fn new(
        session: Peer<RoleClient>,
        server_name: &str,
        tool_def: &McpToolDef,
        tool_timeout: Duration,
    ) -> Self {
        Self::with_file_refs(session, server_name, tool_def, tool_timeout, None)
    }

    /// Same as [`Self::new`] but with file-reference expansion enabled.
    ///
    /// The resolver carries the workspace sandbox, so references are subject to
    /// the same path restrictions as the filesystem tools.
    pub fn with_file_refs(
        session: Peer<RoleClient>,
        server_name: &str,
        tool_def: &McpToolDef,
        tool_timeout: Duration,
        file_refs: Option<FileRefResolver>,
    ) -> Self {
        let original_name = tool_def.name.to_string();
        let name = wrapped_mcp_tool_name(server_name, &tool_def.name);
        let description = tool_def
            .description
            .as_deref()
            .unwrap_or(&tool_def.name)
            .to_string();
        let json_object = tool_def.input_schema.as_ref();
        let parameters = normalize_schema_for_openai(&Value::Object(json_object.clone()));
        Self {
            session,
            original_name,
            name,
            description,
            parameters: parameters.clone(),
            tool_timeout,
            file_refs,
            server_name: server_name.to_string(),
            exposure: ToolExposure::Direct,
        }
    }

    /// Set whether this tool is declared directly or only after `tool_search` loads it.
    pub fn with_exposure(mut self, exposure: ToolExposure) -> Self {
        self.exposure = exposure;
        self
    }
}

/// Turn what an MCP server answered into a [`ToolResult`]: the text blocks
/// joined, and `is_error` set when the server flagged the call (`isError`).
fn tool_result_from_call(result: CallToolResult) -> ToolResult {
    let server_reported_error = result.is_error.unwrap_or(false);
    let parts: Vec<String> = result
        .content
        .into_iter()
        .map(|block| match block.raw {
            RawContent::Text(t) => t.text,
            other => format!("{other:?}"),
        })
        .collect();
    let content = if parts.is_empty() {
        "(no output)".to_string()
    } else {
        parts.join(
            "
",
        )
    };
    ToolResult {
        content,
        is_error: server_reported_error,
    }
}

#[async_trait]
impl Tool for MCPToolWrapper {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn description(&self) -> String {
        self.description.clone()
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn mcp_server_name(&self) -> Option<String> {
        Some(self.server_name.clone())
    }

    async fn execute(&self, params: &serde_json::Value) -> String {
        self.execute_result(params).await.content
    }

    /// A failed call is an error result: a file reference that could not be
    /// expanded, a timeout, a transport failure, or a result the server itself
    /// flagged with `isError`. Their texts do not start with "Error", so the
    /// legacy prefix check never saw them.
    async fn execute_result(&self, params: &serde_json::Value) -> ToolResult {
        // Substitute any `file://` / `$file` reference with the real file
        // content before dispatch, so binary payloads never have to be emitted
        // as tokens by the model. Failures are returned as tool output rather
        // than sent on, otherwise the server would receive the literal sentinel
        // and reply with a confusing type error.
        let expanded;
        let params = match &self.file_refs {
            Some(resolver) if has_file_reference(params) => match resolver.expand(params) {
                Ok((value, notes)) => {
                    for note in notes {
                        log::info!("MCP tool '{}' expanded file reference: {}", self.name, note);
                    }
                    expanded = value;
                    &expanded
                }
                Err(e) => {
                    log::error!("MCP tool '{}' file reference failed: {}", self.name, e);
                    return ToolResult::error(format!("(file reference error: {e})"));
                }
            },
            _ => params,
        };

        let req = {
            let base = CallToolRequestParams::new(self.original_name.clone());
            match params.as_object().cloned() {
                Some(args) => base.with_arguments(args),
                None => base,
            }
        };

        let result =
            match tokio::time::timeout(self.tool_timeout, self.session.call_tool(req)).await {
                Err(_elapsed) => {
                    log::warn!(
                        "MCP tool '{}' timed out after {}s",
                        self.name,
                        self.tool_timeout.as_secs()
                    );
                    return ToolResult::error(format!(
                        "(MCP tool call timed out after {}s)",
                        self.tool_timeout.as_secs()
                    ));
                }
                Ok(Err(e)) => {
                    log::error!("MCP tool '{}' failed: {}", self.name, e);
                    return ToolResult::error(format!("(MCP tool call failed: {})", e));
                }
                Ok(Ok(r)) => r,
            };

        tool_result_from_call(result)
    }

    /// MCP servers validate their own arguments and their advertised schemas are
    /// often lossy (e.g. Java byte[] rendered as array-of-string while the server
    /// also accepts base64). Do not pre-reject; let the server decide.
    fn validate_params(&self, params: &serde_json::Value) -> Vec<String> {
        mcp_validate_params(params)
    }

    /// Pass arguments through to the MCP server unchanged.
    ///
    /// The default [`Tool::cast_params`] coerces values to match the advertised
    /// schema, which is actively harmful for MCP tools:
    ///
    /// * Remote schemas are frequently lossy or plain wrong. A Java `byte[]`
    ///   parameter is rendered as `{"type":"array","items":{"type":"string"}}`,
    ///   even though the server's Jackson deserializer also accepts a base64
    ///   string and an array of raw numbers.
    /// * The `"string"` branch of `_cast_value` uses `Value::to_string()`, which
    ///   is *serialisation*, not display. Under an `items: {type: string}`
    ///   schema an honest byte array `[255, 216]` is silently rewritten to
    ///   `["255", "216"]`, and structured objects get stringified into JSON text
    ///   that the server then rejects.
    ///
    /// The server is the authority on its own wire format, so we send exactly
    /// what the model produced.
    fn cast_params(&self, params: &serde_json::Value) -> serde_json::Value {
        mcp_cast_params(params)
    }
}

/// Argument validation for MCP tools: always accept.
///
/// Free function so the behaviour is unit-testable without a live MCP session.
/// See [`MCPToolWrapper::validate_params`] for the rationale.
fn mcp_validate_params(_params: &serde_json::Value) -> Vec<String> {
    Vec::new()
}

/// Argument casting for MCP tools: identity.
///
/// Free function so the behaviour is unit-testable without a live MCP session.
/// See [`MCPToolWrapper::cast_params`] for the rationale.
fn mcp_cast_params(params: &serde_json::Value) -> serde_json::Value {
    params.clone()
}

/// Test fixtures shared with other modules' tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::McpServerConfig;

    /// A stdio MCP server in a few lines of Python (written to `dir`) that answers
    /// `initialize` and lists `tool_names`. `None` when no Python is on `PATH`, so tests
    /// using it skip instead of failing.
    pub(crate) fn fake_python_mcp_server(
        dir: &std::path::Path,
        tool_names: &[&str],
    ) -> Option<McpServerConfig> {
        let python = ["python3", "python"].into_iter().find(|candidate| {
            std::process::Command::new(candidate)
                .args(["-c", "print(1)"])
                .output()
                .is_ok_and(|output| output.status.success())
        })?;
        let tool_names_json = serde_json::to_string(tool_names).ok()?;
        let script = dir.join("fake_mcp_server.py");
        std::fs::write(
            &script,
            format!(
                "import sys, json\n\
                 NAMES = json.loads('{tool_names_json}')\n\
                 for line in sys.stdin:\n\
                 \x20   msg = json.loads(line)\n\
                 \x20   method = msg.get('method')\n\
                 \x20   if method == 'initialize':\n\
                 \x20       res = {{'protocolVersion': msg['params']['protocolVersion'], 'capabilities': {{'tools': {{}}}}, 'serverInfo': {{'name': 'fake', 'version': '1'}}}}\n\
                 \x20   elif method == 'tools/list':\n\
                 \x20       res = {{'tools': [{{'name': n, 'description': 'p', 'inputSchema': {{'type': 'object', 'properties': {{}}}}}} for n in NAMES]}}\n\
                 \x20   else:\n\
                 \x20       continue\n\
                 \x20   print(json.dumps({{'jsonrpc': '2.0', 'id': msg['id'], 'result': res}}), flush=True)\n"
            ),
        )
        .ok()?;
        Some(McpServerConfig {
            command: python.to_string(),
            args: vec![script.to_string_lossy().to_string()],
            ..McpServerConfig::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── enabledTools ──────────────────────────────────────────────────────────

    fn entries(list: &[&str]) -> Vec<String> {
        list.iter().map(|entry| entry.to_string()).collect()
    }

    #[test]
    fn wrapped_mcp_tool_name_prefixes_server_and_tool() {
        assert_eq!(
            wrapped_mcp_tool_name("ouryagya-strapi", "list_new"),
            "mcp_ouryagya-strapi_list_new"
        );
    }

    fn is_provider_safe(name: &str) -> bool {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    #[test]
    fn wrapped_names_are_sanitised_for_provider_regex() {
        let name = wrapped_mcp_tool_name("German Intranet Strapi MCP", "list.x é");
        assert_eq!(name, "mcp_German_Intranet_Strapi_MCP_list_x__");
        assert!(is_provider_safe(&name));
    }

    #[test]
    fn long_names_are_truncated_to_the_provider_limit_with_a_stable_hash() {
        let long_tool = "t".repeat(100);
        let name = wrapped_mcp_tool_name("srv", &long_tool);
        assert_eq!(name.len(), MAX_TOOL_NAME_LENGTH);
        assert!(is_provider_safe(&name));
        assert_eq!(name, wrapped_mcp_tool_name("srv", &long_tool));
    }

    #[test]
    fn long_names_sharing_a_prefix_stay_distinct() {
        let shared = "x".repeat(80);
        let first = wrapped_mcp_tool_name("srv", &format!("{shared}a"));
        let second = wrapped_mcp_tool_name("srv", &format!("{shared}b"));
        assert_ne!(first, second);
    }

    #[test]
    fn names_at_the_limit_are_not_truncated() {
        let tool = "t".repeat(MAX_TOOL_NAME_LENGTH - "mcp_s_".len());
        let name = wrapped_mcp_tool_name("s", &tool);
        assert_eq!(name, format!("mcp_s_{tool}"));
    }

    #[test]
    fn enabled_tools_match_a_truncated_tool() {
        let raw = "t".repeat(100);
        let wrapped = wrapped_mcp_tool_name("srv", &raw);
        assert!(is_mcp_tool_enabled(
            &entries(&[raw.as_str()]),
            "srv",
            &wrapped
        ));
    }

    #[test]
    fn already_valid_names_are_unchanged() {
        assert_eq!(sanitize_tool_name_segment("a-b_C9"), "a-b_C9");
    }

    #[test]
    fn enabled_tools_match_for_server_with_spaces() {
        let wrapped = wrapped_mcp_tool_name("My Server", "list.new");
        assert!(is_mcp_tool_enabled(
            &entries(&["list.new"]),
            "My Server",
            &wrapped
        ));
        assert!(is_mcp_tool_enabled(
            &entries(&[wrapped.as_str()]),
            "My Server",
            &wrapped
        ));
        assert!(!is_mcp_tool_enabled(
            &entries(&["other"]),
            "My Server",
            &wrapped
        ));
    }

    #[test]
    fn the_wildcard_enables_every_tool() {
        assert!(is_mcp_tool_enabled(
            &entries(&["*"]),
            "cms",
            "mcp_cms_list_new"
        ));
        assert!(is_mcp_tool_enabled(
            &entries(&["get_new", "*"]),
            "cms",
            "mcp_cms_list_new"
        ));
    }

    #[test]
    fn an_empty_list_enables_no_tool() {
        assert!(!is_mcp_tool_enabled(&[], "cms", "mcp_cms_list_new"));
    }

    #[test]
    fn raw_and_wrapped_names_both_enable_a_tool() {
        let enabled = entries(&["list_new", "mcp_cms_get_new"]);

        assert!(is_mcp_tool_enabled(&enabled, "cms", "mcp_cms_list_new"));
        assert!(is_mcp_tool_enabled(&enabled, "cms", "mcp_cms_get_new"));
        assert!(!is_mcp_tool_enabled(&enabled, "cms", "mcp_cms_delete_new"));
    }

    #[test]
    fn names_are_matched_exactly_not_by_prefix() {
        let enabled = entries(&["list_new"]);
        assert!(!is_mcp_tool_enabled(
            &enabled,
            "cms",
            "mcp_cms_list_news-tag"
        ));
    }

    #[test]
    fn a_wrapped_name_of_another_server_does_not_match() {
        let enabled = entries(&["mcp_other_list_new"]);
        assert!(!is_mcp_tool_enabled(&enabled, "cms", "mcp_cms_list_new"));
    }

    #[test]
    fn server_names_with_dashes_and_underscores_match_raw_names() {
        let enabled = entries(&["list_new"]);
        assert!(is_mcp_tool_enabled(
            &enabled,
            "our_yagya-cms",
            "mcp_our_yagya-cms_list_new"
        ));
    }

    #[test]
    fn unmatched_enabled_tools_reports_entries_that_name_no_tool() {
        let enabled = entries(&["*", "list_new", "mcp_cms_get_new", "lst_new", "mcp_other_x"]);
        let tools = entries(&["mcp_cms_list_new", "mcp_cms_get_new"]);

        assert_eq!(
            unmatched_enabled_tools(&enabled, "cms", &tools),
            vec!["lst_new", "mcp_other_x"]
        );
    }
    use serde_json::json;

    #[test]
    fn http_transport_config_accepts_stateless_servers() {
        let config = McpServerConfig {
            url: "https://mcp.example.com/v2/mcp".to_string(),
            ..McpServerConfig::default()
        };
        let transport_config = http_transport_config(&config).unwrap();
        assert!(
            transport_config.allow_stateless,
            "a server that hands out no session id must be accepted"
        );
    }

    #[test]
    fn http_transport_config_rejects_invalid_header_names() {
        let mut config = McpServerConfig {
            url: "https://mcp.example.com/mcp".to_string(),
            ..McpServerConfig::default()
        };
        config
            .headers
            .insert("bad header name".to_string(), "x".to_string());
        assert!(matches!(
            http_transport_config(&config),
            Err(ConnectMcpError::InvalidHeader(_))
        ));
    }

    fn unreachable_stdio_server() -> McpServerConfig {
        McpServerConfig {
            command: "definitely-not-a-real-mcp-program-xyz".to_string(),
            ..McpServerConfig::default()
        }
    }

    #[tokio::test]
    async fn connect_mcp_servers_independently_reports_every_failure_in_input_order() {
        let batch = connect_mcp_servers_independently(
            vec![
                ("zeta".to_string(), unreachable_stdio_server()),
                ("alpha".to_string(), unreachable_stdio_server()),
            ],
            None,
        )
        .await;

        assert!(batch.connected.is_empty());
        let failed_names: Vec<&str> = batch.failed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(failed_names, vec!["zeta", "alpha"]);
    }

    /// A minimal stdio MCP server (initialize + tools/list) written in Python, so the
    /// mixed working/broken case can be tested without a real server. `None` when no
    /// working Python is available, in which case the test is skipped.
    fn fake_python_mcp_server(dir: &std::path::Path) -> Option<McpServerConfig> {
        test_support::fake_python_mcp_server(dir, &["ping"])
    }

    #[tokio::test]
    async fn connect_mcp_servers_independently_keeps_working_servers_when_another_fails() {
        let dir = tempfile::tempdir().unwrap();
        let Some(working) = fake_python_mcp_server(dir.path()) else {
            eprintln!("skipped: no working python on PATH");
            return;
        };

        let batch = connect_mcp_servers_independently(
            vec![
                ("broken".to_string(), unreachable_stdio_server()),
                ("working".to_string(), working),
            ],
            None,
        )
        .await;

        let connected_names: Vec<&str> = batch.connected.iter().map(|(n, _)| n.as_str()).collect();
        let failed_names: Vec<&str> = batch.failed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(connected_names, vec!["working"]);
        assert_eq!(failed_names, vec!["broken"]);
        assert_eq!(batch.connected[0].1.tools.len(), 1);
        assert_eq!(batch.connected[0].1.tools[0].name(), "mcp_working_ping");
    }

    #[tokio::test]
    async fn connect_mcp_servers_independently_with_no_servers_is_empty() {
        let batch = connect_mcp_servers_independently(Vec::new(), None).await;
        assert!(batch.connected.is_empty() && batch.failed.is_empty());
    }

    #[test]
    fn resolve_stdio_command_keeps_unknown_command_as_written() {
        assert_eq!(
            resolve_stdio_command("definitely-not-a-real-program-xyz"),
            std::ffi::OsString::from("definitely-not-a-real-program-xyz")
        );
    }

    #[test]
    fn resolve_stdio_command_finds_program_on_path() {
        // `cargo` is on PATH whenever this test runs; on Windows it resolves via PATHEXT.
        let resolved = std::path::PathBuf::from(resolve_stdio_command("cargo"));
        assert!(
            resolved.is_absolute(),
            "expected absolute path, got {resolved:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_stdio_command_finds_cmd_shim_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("rust_bot_fake_shim.cmd");
        std::fs::write(&shim, "@echo off").unwrap();
        let original_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(&original_path));
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
        }
        let resolved = resolve_stdio_command("rust_bot_fake_shim");
        unsafe {
            std::env::set_var("PATH", original_path);
        }
        assert_eq!(std::path::PathBuf::from(resolved), shim);
    }

    // ── positive cases ────────────────────────────────────────────────────────

    #[test]
    fn test_nullable_string_returns_string_branch() {
        // Typical JSON Schema nullable string: anyOf: [{type:string},{type:null}]
        let options = json!([{"type": "string"}, {"type": "null"}]);
        let result = extract_nullable_branch(options);
        assert!(result.is_some());
        let (branch, is_nullable) = result.unwrap();
        assert_eq!(branch, json!({"type": "string"}));
        assert!(is_nullable);
    }

    #[test]
    fn test_nullable_object_returns_object_branch() {
        let options = json!([{"type": "null"}, {"type": "object", "properties": {}}]);
        let (branch, is_nullable) = extract_nullable_branch(options).unwrap();
        assert_eq!(branch["type"], "object");
        assert!(is_nullable);
    }

    #[test]
    fn test_null_branch_can_appear_first_or_last() {
        // null first
        let opts_null_first = json!([{"type": "null"}, {"type": "integer"}]);
        let (b1, _) = extract_nullable_branch(opts_null_first).unwrap();
        assert_eq!(b1["type"], "integer");

        // null last
        let opts_null_last = json!([{"type": "integer"}, {"type": "null"}]);
        let (b2, _) = extract_nullable_branch(opts_null_last).unwrap();
        assert_eq!(b2["type"], "integer");
    }

    // ── negative cases ────────────────────────────────────────────────────────

    #[test]
    fn test_non_array_input_returns_none() {
        assert!(extract_nullable_branch(json!({"type": "string"})).is_none());
        assert!(extract_nullable_branch(json!("string")).is_none());
        assert!(extract_nullable_branch(json!(null)).is_none());
    }

    #[test]
    fn test_no_null_branch_returns_none() {
        // Two non-null branches — not a simple nullable union.
        let options = json!([{"type": "string"}, {"type": "integer"}]);
        assert!(extract_nullable_branch(options).is_none());
    }

    #[test]
    fn test_multiple_non_null_branches_returns_none() {
        // null + two non-null types — ambiguous, should return None.
        let options = json!([{"type": "string"}, {"type": "integer"}, {"type": "null"}]);
        assert!(extract_nullable_branch(options).is_none());
    }

    #[test]
    fn test_array_containing_non_object_returns_none() {
        // A bare string in the array is not a valid JSON Schema type object.
        let options = json!(["string", {"type": "null"}]);
        assert!(extract_nullable_branch(options).is_none());
    }

    #[test]
    fn test_only_null_branch_returns_none() {
        let options = json!([{"type": "null"}]);
        assert!(extract_nullable_branch(options).is_none());
    }

    // ── normalize_schema_for_openai ───────────────────────────────────────────

    #[test]
    fn test_normalize_non_dict_returns_empty_object_schema() {
        for bad in [json!("string"), json!(42), json!(null), json!([1, 2])] {
            let result = normalize_schema_for_openai(&bad);
            assert_eq!(result, json!({"type": "object", "properties": {}}));
        }
    }

    #[test]
    fn test_normalize_nullable_type_list() {
        let schema = json!({"type": ["string", "null"]});
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["type"], "string");
        assert_eq!(result["nullable"], true);
        // Non-object type: no properties/required injected
        assert!(result.get("properties").is_none());
    }

    #[test]
    fn test_normalize_nullable_type_list_null_first() {
        let schema = json!({"type": ["null", "integer"]});
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["type"], "integer");
        assert_eq!(result["nullable"], true);
    }

    #[test]
    fn test_normalize_any_of_nullable() {
        let schema = json!({"anyOf": [{"type": "string"}, {"type": "null"}]});
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["type"], "string");
        assert_eq!(result["nullable"], true);
        assert!(result.get("anyOf").is_none());
    }

    #[test]
    fn test_normalize_one_of_nullable() {
        let schema = json!({"oneOf": [{"type": "null"}, {"type": "number"}]});
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["type"], "number");
        assert_eq!(result["nullable"], true);
        assert!(result.get("oneOf").is_none());
    }

    #[test]
    fn test_normalize_one_of_non_nullable_left_alone() {
        // Two non-null branches — not a simple nullable union, left untouched
        let schema = json!({"oneOf": [{"type": "string"}, {"type": "integer"}]});
        let result = normalize_schema_for_openai(&schema);
        assert!(result.get("oneOf").is_some());
        assert!(result.get("nullable").is_none());
    }

    #[test]
    fn test_normalize_object_gets_default_properties_and_required() {
        let schema = json!({"type": "object"});
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["properties"], json!({}));
        assert_eq!(result["required"], json!([]));
    }

    #[test]
    fn test_normalize_object_existing_properties_preserved() {
        let schema = json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]});
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["properties"]["name"]["type"], "string");
        assert_eq!(result["required"], json!(["name"]));
    }

    #[test]
    fn test_normalize_recursive_properties() {
        // A nested nullable field inside properties should also be normalized
        let schema = json!({
            "type": "object",
            "properties": {
                "tag": {"type": ["string", "null"]}
            }
        });
        let result = normalize_schema_for_openai(&schema);
        let tag = &result["properties"]["tag"];
        assert_eq!(tag["type"], "string");
        assert_eq!(tag["nullable"], true);
    }

    #[test]
    fn test_normalize_recursive_items() {
        let schema = json!({
            "type": "array",
            "items": {"anyOf": [{"type": "number"}, {"type": "null"}]}
        });
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["items"]["type"], "number");
        assert_eq!(result["items"]["nullable"], true);
    }

    #[test]
    fn test_normalize_non_object_schema_no_extra_keys_injected() {
        let schema = json!({"type": "string", "minLength": 1});
        let result = normalize_schema_for_openai(&schema);
        assert!(result.get("properties").is_none());
        assert!(result.get("required").is_none());
        assert_eq!(result["minLength"], 1);
    }

    #[test]
    fn test_normalize_passthrough_non_dict_property_value() {
        // Property values that are not objects should pass through unchanged
        let schema = json!({
            "type": "object",
            "properties": {
                "raw": true
            }
        });
        let result = normalize_schema_for_openai(&schema);
        assert_eq!(result["properties"]["raw"], true);
    }

    #[test]
    fn test_normalize_inlines_defs_refs() {
        // Mirrors EMS / Moonshot failure: nested $ref to #/$defs/ISimpleDate
        let schema = json!({
            "type": "object",
            "properties": {
                "eventData": {
                    "type": "object",
                    "properties": {
                        "deleteDateList": {
                            "type": "array",
                            "items": { "$ref": "#/$defs/ISimpleDate" }
                        }
                    }
                }
            },
            "$defs": {
                "ISimpleDate": {
                    "type": "object",
                    "properties": {
                        "year": { "type": "integer" },
                        "month": { "type": "integer" },
                        "day": { "type": "integer" }
                    },
                    "required": ["year", "month", "day"]
                }
            }
        });
        let result = normalize_schema_for_openai(&schema);
        assert!(result.get("$defs").is_none());
        let items = &result["properties"]["eventData"]["properties"]["deleteDateList"]["items"];
        assert!(items.get("$ref").is_none());
        assert_eq!(items["type"], "object");
        assert_eq!(items["properties"]["year"]["type"], "integer");
        assert_eq!(items["required"], json!(["year", "month", "day"]));
    }

    #[test]
    fn test_normalize_inlines_nested_defs_with_root_absolute_ref() {
        // EMS places $defs under properties.eventData but refs #/$defs/...
        let schema = json!({
            "type": "object",
            "properties": {
                "eventData": {
                    "$defs": {
                        "ISimpleDate": { "type": "object" }
                    },
                    "type": "object",
                    "properties": {
                        "deleteDateList": {
                            "type": "array",
                            "items": { "$ref": "#/$defs/ISimpleDate" }
                        }
                    }
                }
            }
        });
        let result = normalize_schema_for_openai(&schema);
        let event_data = &result["properties"]["eventData"];
        assert!(event_data.get("$defs").is_none());
        let items = &event_data["properties"]["deleteDateList"]["items"];
        assert!(items.get("$ref").is_none());
        assert_eq!(items["type"], "object");
    }

    #[test]
    fn test_normalize_inlines_definitions_refs() {
        let schema = json!({
            "type": "object",
            "properties": {
                "when": { "$ref": "#/definitions/Date" }
            },
            "definitions": {
                "Date": { "type": "string", "format": "date" }
            }
        });
        let result = normalize_schema_for_openai(&schema);
        assert!(result.get("definitions").is_none());
        assert_eq!(result["properties"]["when"]["type"], "string");
        assert_eq!(result["properties"]["when"]["format"], "date");
    }

    #[test]
    fn test_normalize_breaks_circular_refs() {
        let schema = json!({
            "type": "object",
            "properties": {
                "node": { "$ref": "#/$defs/Node" }
            },
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "child": { "$ref": "#/$defs/Node" }
                    }
                }
            }
        });
        let result = normalize_schema_for_openai(&schema);
        let child = &result["properties"]["node"]["properties"]["child"];
        assert!(child.get("$ref").is_none());
        assert_eq!(child["type"], "object");
    }

    // ── MCP argument passthrough ──────────────────────────────────────────────
    //
    // Regression coverage for binary/base64 uploads. A real MCP server (EMS,
    // Spring/Jackson) advertises a Java `byte[]` parameter as
    // `{"type":"array","items":{"type":"string"}}` while actually accepting a
    // base64 string, an array of numbers, and an array of numeric strings.
    // The default `Tool` behaviour rejected the base64 form outright and
    // rewrote numeric arrays, so both overrides must stay in place.

    /// Stub tool reproducing the lossy `saveEventImageForEventId` schema.
    struct LossySchemaTool;

    #[async_trait]
    impl Tool for LossySchemaTool {
        fn name(&self) -> String {
            "mcp_ems_saveEventImageForEventId".to_string()
        }
        fn description(&self) -> String {
            String::new()
        }
        fn parameters(&self) -> serde_json::Value {
            json!({
                "type": "object",
                "properties": {
                    "eventId": {"type": "integer", "format": "int64"},
                    "content": {"type": "array", "items": {"type": "string"}},
                    "imagePos": {"type": "integer", "format": "int32"},
                    "name": {"type": "string"}
                },
                "required": ["eventId", "content", "imagePos", "name"]
            })
        }
        async fn execute(&self, _params: &serde_json::Value) -> String {
            String::new()
        }
        // Deliberately inherits the default cast_params / validate_params.
    }

    /// The default trait impl is what broke base64 uploads: a plain string is
    /// rejected against an `array` schema before the request ever leaves.
    #[test]
    fn test_default_validation_rejects_base64_string() {
        let tool = LossySchemaTool;
        let params = json!({
            "eventId": 7255314,
            "content": "/9j/4AAQSkZJRg==",
            "imagePos": 4,
            "name": "probe.jpg"
        });
        let errors = tool.validate_params(&params);
        assert!(
            errors.iter().any(|e| e.contains("should be array")),
            "expected default impl to reject base64 string, got {errors:?}"
        );
    }

    /// The default cast also mangles an honest byte array into strings.
    #[test]
    fn test_default_cast_mangles_numeric_byte_array() {
        let tool = LossySchemaTool;
        let params = json!({"content": [255, 216, 255, 217]});
        let cast = tool.cast_params(&params);
        assert_eq!(
            cast["content"],
            json!(["255", "216", "255", "217"]),
            "default cast should stringify bytes (documents the bug being fixed)"
        );
    }

    /// `MCPToolWrapper::validate_params` must accept every wire form the server
    /// understands, including the base64 string the default impl rejected.
    #[test]
    fn test_mcp_validate_params_accepts_any_shape() {
        for content in [
            json!("/9j/4AAQSkZJRg=="),
            json!([255, 216, 255, 217]),
            json!(["255", "216"]),
            json!(null),
        ] {
            let params = json!({"content": content});
            // An empty error list means `ToolRegistry::prepare_call` proceeds
            // to execute instead of failing the call up front.
            let errors = mcp_validate_params(&params);
            assert!(
                errors.is_empty(),
                "MCP wrapper must not pre-reject params: {params}"
            );
        }
    }

    /// `MCPToolWrapper::cast_params` must be an identity transform so binary
    /// payloads reach the server byte-for-byte.
    #[test]
    fn test_mcp_cast_params_is_identity() {
        let params = json!({
            "eventId": 7255314,
            "content": [255, 216, 255, 217],
            "imagePos": 4,
            "name": "probe.jpg"
        });
        // Identity contract: bytes stay numbers, integers stay integers.
        let cast = mcp_cast_params(&params);
        assert_eq!(cast, params);
        assert_eq!(cast["content"][0], json!(255));
        assert!(cast["content"][0].is_number());
        assert!(cast["eventId"].is_number());
    }

    use crate::config::schema::McpServerConfig;

    #[tokio::test]
    async fn load_mcp_tools_fails_unknown_transport() {
        let cfg = McpServerConfig::default();
        assert!(matches!(
            load_mcp_tools_from_config(&cfg, "test").await,
            Err(LoadMcpToolsError::Connect(
                ConnectMcpError::UnknownTransport
            )),
        ));
    }

    // ── tool_result_from_call ─────────────────────────────────────────────────

    #[test]
    fn a_result_the_server_flagged_as_an_error_is_an_error() {
        let result =
            tool_result_from_call(CallToolResult::error(vec![rmcp::model::Content::text(
                "quota exceeded",
            )]));
        assert!(result.is_error);
        assert_eq!(result.content, "quota exceeded");
    }

    #[test]
    fn a_normal_result_is_ok_even_when_its_text_starts_with_error() {
        let result =
            tool_result_from_call(CallToolResult::success(vec![rmcp::model::Content::text(
                "Error: this is a log line the tool fetched",
            )]));
        assert!(!result.is_error);
    }

    #[test]
    fn text_blocks_are_joined_and_an_empty_result_says_so() {
        let joined = tool_result_from_call(CallToolResult::success(vec![
            rmcp::model::Content::text("a"),
            rmcp::model::Content::text("b"),
        ]));
        assert_eq!(
            joined.content,
            "a
b"
        );
        let empty = tool_result_from_call(CallToolResult::success(vec![]));
        assert_eq!(empty.content, "(no output)");
        assert!(!empty.is_error);
    }
}
