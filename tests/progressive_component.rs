use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use wanaku_feature_tool_handler::config::HandlerDefinition;
use wanaku_feature_tool_handler::state::HandlerState;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::registry::{NamespaceEntry, ToolRegistry};
use wanaku_types::wasm::{HostError, HostErrorKind, McpHostClient, ToolHandler, ToolTarget};

struct Catalog(RuntimeRegistry);

#[async_trait::async_trait]
impl McpHostClient for Catalog {
    async fn request(
        &self,
        method: &str,
        namespace: &str,
        params: Value,
    ) -> Result<Value, HostError> {
        match (namespace, method) {
            ("fixture-progressive", "tools/get") if params["name"] == "search" => {
                let tool = self.0.get_tool(namespace, "search").ok_or_else(|| {
                    HostError::new(HostErrorKind::NotFound, "missing search binding")
                })?;
                Ok(json!({"definition": {"name":"search", "inputSchema":tool.input_schema}}))
            }
            ("fixture-all", "tools/list") => {
                Ok(json!({"tools":[{"name":"Echo"}, {"name":"Bravo"}, {"name":"Alpha"}]}))
            }
            ("fixture-all", "tools/get") if params["name"] == "Echo" => Ok(
                json!({"definition":{"name":"Echo","inputSchema":{"type":"object"},"_meta":{"retained":true}}}),
            ),
            ("fixture-all", "tools/call") if params["name"] == "Echo" => {
                Ok(json!({"content":[], "structuredContent":params["arguments"], "isError":true}))
            }
            _ => Err(HostError::new(
                HostErrorKind::Denied,
                "unexpected host request",
            )),
        }
    }
}

fn generate_bindings() -> Result<Vec<HandlerDefinition>> {
    let path = PathBuf::from(
        std::env::var_os("RHAF_PROGRESSIVE_COMPONENT")
            .context("set RHAF_PROGRESSIVE_COMPONENT to the portable component path")?,
    );
    let config = tempfile::NamedTempFile::new()?;
    std::fs::write(config.path(), "search: {max_results: 2}")?;
    let output = Command::new(env!("CARGO_BIN_EXE_rhaf-portal-core"))
        .arg("--rhaf-config")
        .arg(config.path())
        .args(["progressive-bindings", "--base", "fixture", "--component"])
        .arg(path)
        .output()?;
    ensure!(
        output.status.success(),
        "binding generation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn configured_host() -> Result<(HandlerState, Arc<Catalog>)> {
    let registry = RuntimeRegistry::new();
    for name in ["fixture-progressive", "fixture-all"] {
        let namespace = serde_json::from_value::<NamespaceEntry>(json!({"name":name}))?;
        registry
            .try_register_namespace(namespace)
            .map_err(|error| anyhow!(error))?;
    }
    let state = HandlerState::new(registry.clone());
    state
        .replace(generate_bindings()?)
        .map_err(|error| anyhow!(error))?;
    Ok((state, Arc::new(Catalog(registry))))
}

fn target(state: &HandlerState, name: &str) -> Result<ToolTarget> {
    let binding = state
        .get("fixture-progressive", name)
        .map_err(|error| anyhow!(error))?
        .context("missing progressive binding")?;
    Ok(ToolTarget {
        namespace: "fixture-progressive".into(),
        name: name.into(),
        binding_id: binding.tool.id,
    })
}

async fn check_search(state: &HandlerState, client: &Arc<Catalog>) -> Result<()> {
    let binding = state
        .get("fixture-progressive", "search")
        .map_err(|error| anyhow!(error))?
        .context("missing search binding")?;
    assert_eq!(
        binding.tool.input_schema["properties"]["limit"]["maximum"],
        2
    );
    let target = target(state, "search")?;
    let result = state
        .call(target.clone(), json!({}), client.clone())
        .await?;
    assert_eq!(
        result["structuredContent"],
        json!({
            "tools":[{"name":"Alpha"},{"name":"Bravo"}],"total":3,"limit":2,"offset":0,"hasMore":true
        })
    );
    let floats = serde_json::from_str(r#"{"limit":1.0,"offset":1e0}"#)?;
    let result = state.call(target.clone(), floats, client.clone()).await?;
    assert_eq!(
        result["structuredContent"]["tools"],
        json!([{"name":"Bravo"}])
    );
    let result = state.call(target, json!({"limit":3}), client.clone()).await;
    assert!(matches!(result, Err(error) if error.kind == HostErrorKind::InvalidArguments));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a built wasm32-wasip2 component"]
async fn configured_wanaku_host_forwards_public_arguments() -> Result<()> {
    let (state, client) = configured_host()?;
    check_search(&state, &client).await?;
    let describe = state
        .call(
            target(&state, "describe")?,
            json!({"name":"Echo"}),
            client.clone(),
        )
        .await?;
    assert_eq!(
        describe["structuredContent"]["_meta"],
        json!({"retained":true})
    );
    let arguments = json!({"nested":[42,true,null,{"text":"42"}]});
    let invoke = state
        .call(
            target(&state, "invoke")?,
            json!({"name":"Echo","arguments":arguments}),
            client,
        )
        .await?;
    assert_eq!(
        invoke,
        json!({"content":[],"structuredContent":arguments,"isError":true})
    );
    Ok(())
}
