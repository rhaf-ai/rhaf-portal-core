use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use wanaku_feature_tool_handler::ToolHandlerFeature;
use wanaku_feature_tool_handler::state::HandlerState;
use wanaku_infra::registry::{DiscoveredForward, ForwardCapabilities, ForwardDiscoveryRequest};
use wanaku_server::management::WanakuManagementService;
use wanaku_types::feature::{Feature, HttpContext};
use wanaku_types::registry::{ForwardRegistry, NamespaceRegistry, ToolRegistry};

use crate::lifecycle::{Lifecycle, LifecycleError, WriteError, WriteMode};
use crate::progressive::{self, GENERATED_OWNER, ProgressiveHost};

use super::{RuntimeRegistry, forward, reconnect};

#[tokio::test]
async fn refresh_repairs_missing_tool_and_stale_probe_cannot_restore_deleted_owner() -> Result<()> {
    let registry = RuntimeRegistry::new();
    let directory = tempfile::tempdir()?;
    let (reconnect, handlers) = runtime(&registry, directory.path())?;
    let lifecycle = &reconnect.lifecycle;
    let initial = reserve(lifecycle).await?;
    probe(lifecycle, begin_refresh(lifecycle)?)
        .await
        .context("initial refresh")?;
    assert_owner(&handlers, &initial)?;

    registry.remove_tool("managed-progressive", "search");
    probe(lifecycle, begin_refresh(lifecycle)?)
        .await
        .context("repair refresh")?;
    assert!(registry.get_tool("managed-progressive", "search").is_some());
    let stale = begin_refresh(lifecycle)?;
    lifecycle.delete("remote", &reconnect.broker).await?;
    assert!(handlers.list().map_err(anyhow::Error::msg)?.is_empty());

    let replacement = reserve(lifecycle).await?;
    assert_ne!(initial, replacement);
    assert!(probe(lifecycle, stale).await.is_none());
    assert!(handlers.list().map_err(anyhow::Error::msg)?.is_empty());
    probe(lifecycle, begin_refresh(lifecycle)?)
        .await
        .context("new registration refresh")?;
    assert_owner(&handlers, &replacement)?;
    Ok(())
}

fn runtime(
    registry: &RuntimeRegistry,
    directory: &std::path::Path,
) -> Result<(super::Reconnect, HandlerState)> {
    runtime_with_gate(registry, directory, FailUpdate::default())
}

fn runtime_with_gate(
    registry: &RuntimeRegistry,
    directory: &std::path::Path,
    gate: FailUpdate,
) -> Result<(super::Reconnect, HandlerState)> {
    let mut reconnect = reconnect(registry);
    let feature = ToolHandlerFeature::new(registry.clone());
    let state = feature.state();
    let management = Arc::new(WanakuManagementService::new(
        registry.clone(),
        Arc::clone(&reconnect.broker),
        None,
        vec![Box::new(gate), Box::new(feature)],
    ));
    reconnect.lifecycle = reconnect.lifecycle.with_progressive(ProgressiveHost::new(
        management,
        progressive::install(directory)?,
        rhaf_progressive::DEFAULT_SEARCH_MAXIMUM,
    ));
    Ok((reconnect, state))
}

async fn reserve(lifecycle: &Lifecycle) -> Result<String> {
    reserve_entry(lifecycle, "remote", "managed", false).await
}

async fn reserve_entry(
    lifecycle: &Lifecycle,
    name: &str,
    base: &str,
    available: bool,
) -> Result<String> {
    let registration = lifecycle.reserve(name, base).await?;
    let mut entry = forward("offline");
    entry.name = name.to_owned();
    entry.available = available;
    registration.apply_to_forward(&mut entry)?;
    lifecycle.registry().register_forward(entry);
    lifecycle.activate(&registration).await?;
    Ok(registration.id().to_owned())
}

fn begin_refresh(lifecycle: &Lifecycle) -> Result<ForwardDiscoveryRequest> {
    lifecycle
        .registry()
        .begin_forward_refresh("remote")
        .context("refresh request")
}

async fn probe(lifecycle: &Lifecycle, request: ForwardDiscoveryRequest) -> Option<()> {
    let discovery = DiscoveredForward {
        server_info: None,
        capabilities: ForwardCapabilities {
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
        },
    };
    super::super::publish_probe(lifecycle, (request, Ok(discovery), false), true)
        .await
        .map(|_| ())
}

fn assert_owner(handlers: &HandlerState, owner: &str) -> Result<()> {
    let definitions = handlers.list().map_err(anyhow::Error::msg)?;
    assert_eq!(definitions.len(), 3);
    for definition in definitions {
        assert_eq!(definition.tool.labels[GENERATED_OWNER], owner);
        assert!(definition.tool.forward_id.is_none());
    }
    Ok(())
}

#[derive(Clone, Default)]
struct FailUpdate(Arc<AtomicBool>);

#[async_trait::async_trait]
impl Feature for FailUpdate {
    fn name(&self) -> &'static str {
        "test-fail-handler-update"
    }

    fn register_filters(&self, _: &mut praxis_filter::FilterRegistry) {}

    fn pipeline_extensions(&self) -> Vec<Box<dyn praxis_filter::PipelineExtension>> {
        Vec::new()
    }

    async fn handle_route(&self, ctx: &HttpContext<'_>) -> Option<http::Response<Vec<u8>>> {
        (ctx.method == wanaku_feature_tool_handler::state::RECONCILE_METHOD
            && ctx.path == "/api/v1/tool-handlers"
            && self.0.swap(false, Ordering::SeqCst))
        .then(|| {
            wanaku_types::http_response::json_err(
                http::StatusCode::SERVICE_UNAVAILABLE,
                "test activation failure",
            )
        })
    }

    fn load_yaml_config(&self, _: &serde_yaml::Value) {}

    fn load_env_config(&self) {}
}

#[tokio::test]
async fn identical_create_retries_failed_attachment() -> Result<()> {
    let registry = RuntimeRegistry::new();
    let directory = tempfile::tempdir()?;
    let gate = FailUpdate::default();
    gate.0.store(true, Ordering::SeqCst);
    let (runtime, handlers) = runtime_with_gate(&registry, directory.path(), gate)?;
    let request = serde_json::from_value::<rhaf_api::models::ForwardRequest>(serde_json::json!({
        "name": "remote", "namespaceBase": "managed", "address": forward("offline").address
    }))?;
    let result = create(&runtime, request.clone()).await;
    assert!(matches!(
        result,
        Err(WriteError::Lifecycle(LifecycleError::Attachment))
    ));
    assert!(registry.get_forward("remote").is_none());
    assert!(handlers.list().map_err(anyhow::Error::msg)?.is_empty());
    let owner = runtime
        .lifecycle
        .registration("remote")
        .await?
        .context("reservation")?;
    let (_, created) = create(&runtime, request).await?;
    assert_eq!(created.registration_id, owner.id());
    assert_owner(&handlers, owner.id())
}

async fn create(
    runtime: &super::Reconnect,
    request: rhaf_api::models::ForwardRequest,
) -> Result<(crate::lifecycle::WriteOutcome, rhaf_api::models::Forward), WriteError> {
    Box::pin(
        runtime
            .lifecycle
            .write(request, WriteMode::Create, &runtime.broker, None),
    )
    .await
}

#[tokio::test]
async fn startup_retries_attachment_for_available_forward() -> Result<()> {
    let registry = RuntimeRegistry::new();
    let directory = tempfile::tempdir()?;
    let gate = FailUpdate::default();
    let (runtime, handlers) = runtime_with_gate(&registry, directory.path(), gate.clone())?;
    let owner = reserve_entry(&runtime.lifecycle, "remote", "managed", true).await?;
    gate.0.store(true, Ordering::SeqCst);
    runtime.lifecycle.repair_presentation().await?;
    assert!(!gate.0.load(Ordering::SeqCst));
    assert!(
        registry
            .get_forward("remote")
            .is_some_and(|item| item.available)
    );
    assert_owner(&handlers, &owner)
}

#[tokio::test]
async fn failed_refresh_rolls_back_peer_creation() -> Result<()> {
    let registry = RuntimeRegistry::new();
    let directory = tempfile::tempdir()?;
    let gate = FailUpdate::default();
    let (runtime, handlers) = runtime_with_gate(&registry, directory.path(), gate.clone())?;
    let lifecycle = &runtime.lifecycle;
    let owner = reserve(lifecycle).await?;
    registry
        .try_remove_namespace("managed-progressive")
        .map_err(anyhow::Error::msg)?;
    gate.0.store(true, Ordering::SeqCst);
    assert!(probe(lifecycle, begin_refresh(lifecycle)?).await.is_none());
    assert!(registry.get_namespace("managed-progressive").is_none());
    assert!(handlers.list().map_err(anyhow::Error::msg)?.is_empty());
    assert!(
        registry
            .get_forward("remote")
            .is_some_and(|item| !item.available)
    );

    probe(lifecycle, begin_refresh(lifecycle)?)
        .await
        .context("retry refresh")?;
    assert!(registry.get_namespace("managed-progressive").is_some());
    assert_owner(&handlers, &owner)
}

#[tokio::test]
async fn managed_updates_keep_other_compiled_bindings_with_missing_source() -> Result<()> {
    let registry = RuntimeRegistry::new();
    let directory = tempfile::tempdir()?;
    let (runtime, handlers) = runtime(&registry, directory.path())?;
    let lifecycle = &runtime.lifecycle;
    reserve_entry(lifecycle, "second", "other", true).await?;
    lifecycle.repair_presentation().await?;

    install_independent(&handlers, directory.path())?;
    let independent = bindings(&registry);

    reserve(lifecycle).await?;
    probe(lifecycle, begin_refresh(lifecycle)?)
        .await
        .context("attach first registration")?;
    registry.remove_tool("managed-progressive", "search");
    probe(lifecycle, begin_refresh(lifecycle)?)
        .await
        .context("repair first registration")?;
    assert_eq!(handlers.list().map_err(anyhow::Error::msg)?.len(), 7);
    lifecycle.delete("remote", &runtime.broker).await?;

    let remaining = bindings(&registry);
    assert_eq!(remaining.len(), 4);
    assert_eq!(remaining, independent);
    Ok(())
}

fn install_independent(handlers: &HandlerState, directory: &std::path::Path) -> Result<()> {
    let independent_source = directory.join("independent.wasm");
    std::fs::copy(directory.join("rhaf_progressive.wasm"), &independent_source)?;
    let mut definitions = handlers.list().map_err(anyhow::Error::msg)?;
    definitions.push(serde_json::from_value(serde_json::json!({
        "tool": {"name":"independent","description":"","type":"wasm","uri":"wasm:default/independent","namespace":"default","inputSchema":{"type":"object"}},
        "path": independent_source
    }))?);
    handlers.replace(definitions).map_err(anyhow::Error::msg)?;
    std::fs::remove_file(independent_source)?;
    Ok(())
}

fn bindings(
    registry: &RuntimeRegistry,
) -> std::collections::HashSet<(Option<String>, String, Option<String>)> {
    registry
        .list_tools()
        .into_iter()
        .map(|tool| (tool.namespace, tool.name, tool.id))
        .collect()
}
