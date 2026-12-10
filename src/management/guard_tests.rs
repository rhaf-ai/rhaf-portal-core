use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::json;
use wanaku_feature_tool_handler::ToolHandlerFeature;
use wanaku_feature_tool_handler::config::HandlerDefinition;
use wanaku_infra::registry::{DiscoveredForward, ForwardCapabilities, RuntimeRegistry};
use wanaku_types::feature::HttpContext;
use wanaku_types::registry::{
    ForwardEntry, NamespaceEntry, NamespaceRegistry, ToolEntry, ToolRegistry,
};

use super::tests::{service, service_with_features};
use super::{RawReservations, handler_snapshot_conflicts};
use rhaf_portal_core::progressive::{GENERATED_OWNER, GENERATED_TEMPLATE};

#[tokio::test]
async fn active_handlers_protect_owned_and_granted_namespaces() -> anyhow::Result<()> {
    let registry = RuntimeRegistry::new();
    for name in ["owner", "grant"] {
        let entry = serde_json::from_value::<NamespaceEntry>(json!({"name":name}))?;
        registry
            .try_register_namespace(entry)
            .map_err(anyhow::Error::msg)?;
    }
    let directory = tempfile::tempdir()?;
    let handlers = persisted_handler(&registry, directory.path())?;
    let service = service_with_features(registry.clone(), vec![Box::new(handlers)]);
    let headers = HeaderMap::new();
    for namespace in ["owner", "grant"] {
        let path = format!("/api/v1/namespaces/{namespace}");
        for (method, body) in [
            ("DELETE", None),
            ("PUT", Some(r#"{"name":"unused","members":["default"]}"#)),
        ] {
            let ctx = HttpContext::new(method, &path, None, body, &headers);
            let response = service.dispatch(&ctx).await;
            assert_eq!(response.status(), StatusCode::CONFLICT, "{method} {path}");
        }
        assert!(
            registry
                .get_namespace(namespace)
                .is_some_and(|entry| !entry.is_virtual())
        );
    }
    remove_handler_and_namespaces(&service).await;
    Ok(())
}

fn persisted_handler(
    registry: &RuntimeRegistry,
    directory: &std::path::Path,
) -> anyhow::Result<ToolHandlerFeature> {
    let component = directory.join("component.wat");
    let source = include_str!("../../tests/fixtures/handler_result.wat")
        .replace("RESULT_JSON", r"{\22content\22:[]}")
        .replace("RESULT_LENGTH", "14");
    std::fs::write(&component, source)?;
    let feature = ToolHandlerFeature::new(registry.clone())
        .with_persistence(directory.join("tool-handlers.json"))
        .map_err(anyhow::Error::msg)?;
    feature
        .state()
        .replace(serde_json::from_value(json!([{
            "tool": {"name":"example", "description":"", "uri":"wasm:owner/example",
                     "type":"wasm", "namespace":"owner", "inputSchema":{"type":"object"}},
            "path": component,
            "allowed_namespaces": ["grant"]
        }]))?)
        .map_err(anyhow::Error::msg)?;
    Ok(feature)
}

async fn remove_handler_and_namespaces(service: &super::ManagementService) {
    for path in [
        "/api/v1/tool-handlers/owner/example",
        "/api/v1/namespaces/owner",
        "/api/v1/namespaces/grant",
    ] {
        let response = service
            .dispatch(&HttpContext::new(
                "DELETE",
                path,
                None,
                None,
                &HeaderMap::new(),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn raw_capability_writes_respect_both_managed_namespaces() -> anyhow::Result<()> {
    let service = service();
    let lifecycle = &service.forwards.lifecycle;
    lifecycle.reserve("managed", "owned").await?;
    let mut headers = HeaderMap::new();
    headers.insert("x-rhaf-internal", HeaderValue::from_static("true"));

    for query in [
        "namespace=owned-all",
        "name%73pace=owned-progressive&namespace=default",
    ] {
        for kind in ["tools", "resources", "prompts"] {
            for (method, suffix) in [("DELETE", ""), ("PUT", "/enable"), ("PUT", "/disable")] {
                let path = format!("/api/v1/{kind}/example{suffix}");
                let response = service
                    .dispatch(&HttpContext::new(
                        method,
                        &path,
                        Some(query),
                        None,
                        &headers,
                    ))
                    .await;
                assert_eq!(
                    response.status(),
                    StatusCode::CONFLICT,
                    "{method} {path} {query}"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn progressive_tool_stays_readable_and_unmanaged_tool_can_change() -> anyhow::Result<()> {
    let service = service();
    let lifecycle = &service.forwards.lifecycle;
    lifecycle.reserve("managed", "owned").await?;
    let registry = lifecycle.registry();
    register_tool(registry, "owned-progressive", "test")?;
    register_tool(registry, "default", "test")?;
    let headers = HeaderMap::new();
    let query = Some("namespace=owned-progressive");
    let item = "/api/v1/tools/example";
    let disable = "/api/v1/tools/example/disable";
    for (method, path, query, expected) in [
        ("PUT", disable, query, StatusCode::CONFLICT),
        ("DELETE", item, query, StatusCode::CONFLICT),
        ("GET", item, query, StatusCode::OK),
        ("PUT", disable, None, StatusCode::OK),
        ("DELETE", item, None, StatusCode::OK),
    ] {
        let response = service
            .dispatch(&HttpContext::new(method, path, query, None, &headers))
            .await;
        assert_eq!(response.status(), expected, "{method} {path}");
    }
    assert!(
        registry
            .get_tool("owned-progressive", "example")
            .is_some_and(|tool| tool.enabled)
    );
    assert!(registry.get_tool("default", "example").is_none());
    Ok(())
}

#[tokio::test]
async fn raw_handler_snapshot_rejects_managed_targets_on_both_paths() -> anyhow::Result<()> {
    let registry = RuntimeRegistry::new();
    let handlers = ToolHandlerFeature::new(registry.clone());
    let service = service_with_features(registry, vec![Box::new(handlers)]);
    service
        .forwards
        .lifecycle
        .reserve("managed", "owned")
        .await?;
    let body = serde_json::to_string(&[generated_binding()?])?;
    let headers = HeaderMap::new();
    for path in ["/api/v1/tool-handlers", "/api/v1/tool-handlers/"] {
        let response = service
            .dispatch(&HttpContext::new("PUT", path, None, Some(&body), &headers))
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn generated_snapshot_must_retain_managed_bindings_unchanged() -> anyhow::Result<()> {
    let service = service();
    let lifecycle = &service.forwards.lifecycle;
    let registration = lifecycle.reserve("managed", "owned").await?;
    let registry = lifecycle.registry();
    registration.mark_active(registry)?;
    let guard = lifecycle.commit_guard().await;
    let reservations = RawReservations {
        registry,
        pending: &guard,
    };
    let mut binding = generated_binding()?;
    binding
        .tool
        .labels
        .insert(GENERATED_OWNER.into(), registration.id().into());
    let current = [binding.clone()];
    assert!(handler_snapshot_conflicts(&reservations, &current, &[]));
    assert!(!handler_snapshot_conflicts(
        &reservations,
        &current,
        &current
    ));

    binding.allowed_namespaces[0] = "default".into();
    assert!(handler_snapshot_conflicts(
        &reservations,
        &current,
        &[binding]
    ));
    Ok(())
}

#[tokio::test]
async fn raw_delete_cannot_remove_current_generated_binding() -> anyhow::Result<()> {
    let service = service();
    let lifecycle = &service.forwards.lifecycle;
    let registration = lifecycle.reserve("managed", "owned").await?;
    registration.mark_active(lifecycle.registry())?;
    let mut tool = generated_binding()?.tool;
    tool.labels
        .insert(GENERATED_OWNER.into(), registration.id().into());
    lifecycle.registry().register_tool(tool);

    let headers = HeaderMap::new();
    let delete = HttpContext::new(
        "DELETE",
        "/api/v1/tool-handlers/owned-progressive/search",
        None,
        None,
        &headers,
    );
    assert_eq!(
        service.dispatch(&delete).await.status(),
        StatusCode::CONFLICT
    );
    Ok(())
}

#[tokio::test]
async fn virtual_scope_requires_both_members_of_an_active_registration() -> anyhow::Result<()> {
    let service = service();
    let lifecycle = &service.forwards.lifecycle;
    let registration = lifecycle.reserve("managed", "owned").await?;
    let paired = r#"{"name":"pair","members":["owned-progressive","owned-all"]}"#;
    assert_eq!(
        create_namespace(&service, paired).await,
        StatusCode::CONFLICT
    );

    registration.mark_active(lifecycle.registry())?;
    for (body, expected) in [
        (
            r#"{"name":"pair","members":["owned-progressive"]}"#,
            StatusCode::CONFLICT,
        ),
        (
            r#"{"name":"pair","members":["owned-all","default"]}"#,
            StatusCode::CONFLICT,
        ),
        (paired, StatusCode::OK),
    ] {
        assert_eq!(create_namespace(&service, body).await, expected);
    }
    Ok(())
}

async fn create_namespace(service: &super::ManagementService, body: &str) -> StatusCode {
    service
        .dispatch(&HttpContext::new(
            "POST",
            "/api/v1/namespaces",
            None,
            Some(body),
            &HeaderMap::new(),
        ))
        .await
        .status()
}

#[test]
fn discovery_cannot_replace_a_generated_binding_at_the_same_identity() -> anyhow::Result<()> {
    let registry = RuntimeRegistry::new();
    let mut generated = generated_binding()?.tool;
    generated.id = Some("wasm-binding-id".into());
    generated.namespace = Some("default".into());
    generated.uri = "wasm:default/search".into();
    registry.register_tool(generated.clone());
    registry
        .try_register_forward(serde_json::from_value::<ForwardEntry>(json!({
            "name": "remote", "address": "http://127.0.0.1:1/mcp", "namespace": "default"
        }))?)
        .map_err(anyhow::Error::msg)?;
    let mut discovered = generated.clone();
    discovered.id = None;
    discovered.type_ = wanaku_types::registry::MCP_FORWARD_TYPE.into();
    discovered.labels.clear();
    assert_discovery_collision(&registry, discovered)?;
    let tool = registry
        .get_tool("default", "search")
        .ok_or_else(|| anyhow::anyhow!("generated search binding missing"))?;
    assert_eq!(tool.id, generated.id);
    assert_eq!(tool.labels, generated.labels);
    assert!(tool.forward_id.is_none());
    Ok(())
}

fn assert_discovery_collision(
    registry: &RuntimeRegistry,
    discovered: ToolEntry,
) -> anyhow::Result<()> {
    let request = registry
        .begin_forward_refresh("remote")
        .ok_or_else(|| anyhow::anyhow!("missing refresh request"))?;
    let update = registry.publish_forward_discovery(
        request,
        Ok(DiscoveredForward {
            server_info: None,
            capabilities: ForwardCapabilities {
                tools: vec![discovered],
                resources: Vec::new(),
                prompts: Vec::new(),
            },
        }),
    )?;
    assert_eq!(update.counts.tools, 0);
    Ok(())
}

fn generated_binding() -> anyhow::Result<HandlerDefinition> {
    Ok(serde_json::from_value(json!({
        "tool": {
            "name": "search",
            "description": "",
            "uri": "wasm:owned-progressive/search",
            "type": "wasm",
            "inputSchema": {"type": "object"},
            "namespace": "owned-progressive",
            "labels": {(GENERATED_OWNER): GENERATED_TEMPLATE}
        },
        "path": "example.wasm",
        "allowed_namespaces": ["owned-all", "owned-progressive"]
    }))?)
}

fn register_tool(registry: &impl ToolRegistry, namespace: &str, kind: &str) -> anyhow::Result<()> {
    let tool: ToolEntry = serde_json::from_value(serde_json::json!({
        "name": "example",
        "description": "",
        "uri": "test://example",
        "type": kind,
        "inputSchema": {"type": "object"},
        "namespace": namespace
    }))?;
    registry.register_tool(tool);
    Ok(())
}

#[tokio::test]
async fn managed_reconciliation_is_private_to_the_runtime() {
    let registry = RuntimeRegistry::new();
    let feature = ToolHandlerFeature::new(registry.clone());
    let service = service_with_features(registry, vec![Box::new(feature)]);
    let headers = HeaderMap::new();
    for path in ["/api/v1/tool-handlers", "/api/v1/tool-handlers/"] {
        let context = HttpContext::new(
            wanaku_feature_tool_handler::state::RECONCILE_METHOD,
            path,
            None,
            Some("[]"),
            &headers,
        );
        assert_eq!(
            service.dispatch(&context).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}
