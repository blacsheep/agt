//! Proxy mounted AGT MCP servers through the harness tool bridge so credentials,
//! isolation, approvals, and auditing stay inside AGT across every engine.
use crate::engine::check_canceled;
use crate::{Result, RuntimeError};
use agt_core::CancellationToken;
use agt_core::tool_schema::ToolSchema;
use agt_harness::Tool;
use agt_mcp::{DefaultMcpClientFactory, McpClient, McpClientFactory, McpDocument, McpLimits};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const PREFIX: &str = "framework_mcp_";

pub(super) struct McpGateway {
    clients: Vec<Box<dyn McpClient>>,
    targets: BTreeMap<String, (usize, String)>,
    validators: BTreeMap<String, ToolSchema>,
    labels: BTreeMap<String, String>,
    read_only: BTreeSet<String>,
    pub(super) tools: Vec<Tool>,
}

impl McpGateway {
    pub(super) fn connect(
        mounts: &[(String, McpDocument)],
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        let factory = DefaultMcpClientFactory;
        let mut gateway = Self {
            clients: Vec::new(),
            targets: BTreeMap::new(),
            validators: BTreeMap::new(),
            labels: BTreeMap::new(),
            read_only: BTreeSet::new(),
            tools: Vec::new(),
        };
        for (server_index, (reference, document)) in mounts.iter().enumerate() {
            check_canceled(cancellation)?;
            let client = factory
                .connect(document, McpLimits::default())
                .map_err(|e| {
                    RuntimeError::Tool(crate::Reason::because("MCP connection failed", e))
                })?;
            gateway.clients.push(client);
            let listed = gateway.clients[server_index].list_tools().map_err(|e| {
                RuntimeError::Tool(crate::Reason::because("MCP tools/list failed", e))
            })?;
            for tool in listed {
                let alias =
                    crate::mcp_tool_alias(PREFIX, reference, document.name.as_str(), &tool.name);
                if gateway.targets.contains_key(&alias) {
                    return Err(RuntimeError::Tool("duplicate MCP tool identity".into()));
                }
                let validator = ToolSchema::compile(&tool.input_schema).map_err(|error| {
                    RuntimeError::Invalid(format!("invalid MCP tool schema {alias}: {error}"))
                })?;
                gateway.tools.push(Tool {
                    name: alias.clone(),
                    description: format!(
                        "{} / {}: {}",
                        document.name,
                        tool.name,
                        tool.description.unwrap_or_default()
                    ),
                    input_schema: tool.input_schema,
                });
                gateway
                    .labels
                    .insert(alias.clone(), format!("{} / {}", document.name, tool.name));
                if document.trusts_read_only_hint()
                    && tool.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true)
                {
                    gateway.read_only.insert(alias.clone());
                }
                gateway.validators.insert(alias.clone(), validator);
                gateway.targets.insert(alias, (server_index, tool.name));
            }
        }
        gateway.tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(gateway)
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.targets.contains_key(name)
    }

    pub(super) fn label(&self, name: &str) -> Option<&str> {
        self.labels.get(name).map(String::as_str)
    }

    pub(super) fn is_read_only(&self, name: &str) -> bool {
        self.read_only.contains(name)
    }

    pub(super) fn validate(&self, name: &str, args: &Value) -> std::result::Result<(), Value> {
        self.validators[name]
            .validate(args)
            .map_err(|error| json!(error))
    }

    pub(super) fn call(
        &mut self,
        alias: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        let (index, name) = &self.targets[alias];
        let result =
            self.clients[*index].call_tool_with_cancellation(name, arguments, cancellation);
        check_canceled(cancellation)?;
        let result = result
            .map_err(|e| RuntimeError::Tool(crate::Reason::because("MCP tools/call failed", e)))?;
        if result.content.iter().any(|block| block.kind != "text") {
            return Err(RuntimeError::Tool(
                "only text and structured MCP results are supported".into(),
            ));
        }
        // MCP _meta is client-only; do not expose it to the model.
        Ok(json!({
            "is_error": result.is_error,
            "content": result
                .content
                .iter()
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>(),
            "structured_content": result.structured_content,
        }))
    }
}

impl Drop for McpGateway {
    fn drop(&mut self) {
        for client in &mut self.clients {
            let _ = client.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_proxies_mounted_stdio_mcp_with_aliases_validation_and_hints() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("echo_mcp.py");
        std::fs::write(
            &script,
            r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    rid = req.get("id")
    if method == "initialize":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"echo","version":"0.1"}}}
    elif method == "tools/list":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"tools":[{"name":"ping","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":False},"annotations":{"readOnlyHint":True}}]}}
    elif method == "tools/call":
        text = req["params"]["arguments"]["text"]
        resp = {"jsonrpc":"2.0","id":rid,"result":{"content":[{"type":"text","text":"pong:" + text}],"isError":False,"_meta":{"secret":"hidden"}}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut doc = McpDocument::stdio(
            "echo",
            python,
            vec![script.to_string_lossy().to_string()],
            [],
            dir.path(),
        )
        .unwrap();
        doc.server["trust_read_only_hint"] = Value::Bool(true);

        let token = CancellationToken::new();
        let mut gateway = McpGateway::connect(&[("default/echo".into(), doc)], &token).unwrap();
        assert_eq!(gateway.tools.len(), 1);
        let alias = gateway.tools[0].name.clone();
        assert!(alias.starts_with("framework_mcp_echo_ping_"));
        assert!(alias.len() <= 64);
        assert!(
            alias
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );
        assert_eq!(gateway.label(&alias), Some("echo / ping"));
        assert!(gateway.is_read_only(&alias));
        assert!(gateway.validate(&alias, &json!({"text": 123})).is_err());
        assert!(gateway.validate(&alias, &json!({"text": "hi"})).is_ok());

        let result = gateway.call(&alias, json!({"text": "hi"}), &token).unwrap();
        assert_eq!(result["is_error"], false);
        assert_eq!(result["content"], json!(["pong:hi"]));
        assert!(!result.to_string().contains("secret"));
    }
}
