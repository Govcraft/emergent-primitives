//! Resolve one trusted transport at startup and open a fresh session per event.
use crate::{Args, Failure, Request};
use acton_mcp::{McpServerConfig, McpService, TransportPlan, client_info, plan_transport};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, CallToolResponse},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{collections::HashSet, process::Stdio};

pub struct Server {
    transport: TransportPlan,
    pub allowed: HashSet<String>,
}

impl Server {
    pub fn new(args: &Args) -> Result<Self, Failure> {
        let allowed: HashSet<_> = args.allow_tool.iter().cloned().collect();
        if allowed.is_empty()
            || allowed
                .iter()
                .any(|s| s.is_empty() || s.trim() != s || s.contains('*'))
        {
            return Err(Failure::config("Specify exact, nonblank tool names"));
        }
        let mut config = match (&args.command, &args.url) {
            (Some(command), None) => McpServerConfig::stdio(command).with_args(&args.arg),
            (None, Some(url))
                if matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none() =>
            {
                McpServerConfig::http(url.as_str())
            }
            _ => {
                return Err(Failure::config(
                    "Set --command or an HTTP(S) --url without credentials, query or fragment",
                ));
            }
        };
        if let Some(var) = &args.auth_token_env {
            config = config.with_auth_token_env(var);
        }
        let transport = plan_transport("mcp-handler", &config, |var| std::env::var(var).ok())
            .map_err(|_| {
                Failure::config("Check the server command and bearer token environment variable")
            })?;
        Ok(Self { transport, allowed })
    }

    // Use the validated Acton plan directly. ConfigConnector detaches the
    // handshake and uses rmcp's default replay on an expired HTTP session.
    async fn connect(&self) -> Result<McpService, Failure> {
        let failed = || Failure::new("connection", "Could not initialize MCP session");
        let client = client_info();
        match &self.transport {
            TransportPlan::Stdio { command, args, .. } => {
                let mut cmd = tokio::process::Command::new(command);
                cmd.args(args).kill_on_drop(true);
                let (transport, _) = TokioChildProcess::builder(cmd)
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|_| failed())?;
                client.serve(transport).await.map_err(|_| failed())
            }
            TransportPlan::Http { url, token } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .reinit_on_expired_session(false);
                config.auth_header = token.clone();
                let http = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .map_err(|_| failed())?;
                client
                    .serve(StreamableHttpClientTransport::with_client(http, config))
                    .await
                    .map_err(|_| failed())
            }
        }
    }

    pub async fn execute(&self, request: Request) -> Result<Value, Failure> {
        let session = self.connect().await?;
        match request {
            Request::Discover => {
                let tools = session
                    .list_all_tools()
                    .await
                    .map_err(|_| Failure::new("discovery", "Could not list MCP tools"))?;
                let mut seen = HashSet::new();
                let mut definitions = Vec::new();
                for tool in tools
                    .iter()
                    .filter(|t| self.allowed.contains(t.name.as_ref()))
                {
                    if !seen.insert(&tool.name) {
                        return Err(Failure::new("discovery", "Duplicate tool definition"));
                    }
                    definitions.push(json!({
                        "name":tool.name,
                        "description":tool.description.as_deref().unwrap_or_default(),
                        "input_schema":tool.input_schema.as_ref()
                    }));
                }
                Ok(json!({"tools":definitions}))
            }
            Request::Call { name, arguments } => {
                let params = CallToolRequestParams::new(name).with_arguments(arguments);
                let response = session
                    .call_tool_once(params)
                    .await
                    .map_err(|_| Failure::new("protocol", "MCP call failed"))?;
                let CallToolResponse::Complete(result) = response else {
                    return Err(Failure::new(
                        "incomplete",
                        "Tool did not return a final result",
                    ));
                };
                if result.is_error == Some(true) {
                    return Err(Failure::new("tool", "Tool reported an error"));
                }
                Ok(
                    json!({"content":result.content, "structured_content":result.structured_content}),
                )
            }
        }
    }
}
