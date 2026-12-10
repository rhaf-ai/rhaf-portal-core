use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};
use http::{HeaderMap, StatusCode};
use rhaf_api::models::{Forward, LifecycleState, Response};
use tokio::sync::Semaphore;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::feature::HttpContext;
use wanaku_types::persistence::{PersistenceBackend, PersistenceError, RegistrySnapshot};
use wanaku_types::registry::{
    BindingRegistry, ForwardEntry, ForwardRegistry, NamespaceRegistry, PromptRegistry,
    ResourceRegistry, ToolRegistry,
};

use crate::management::{ManagementService, tests::service_with_registry};

const COLLECTION: &str = "/api/rhaf/v1/forwards";
const ITEM: &str = "/api/rhaf/v1/forwards/managed";
const WAIT: Duration = Duration::from_secs(3);

struct Storage {
    saved: Mutex<Vec<u8>>,
    fail_marker: AtomicBool,
    fail_create: AtomicBool,
    fail_progressive: AtomicBool,
    fail_final: AtomicBool,
    final_started: Semaphore,
    final_gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Storage {
    fn check_recovery_save(&self, snapshot: &RegistrySnapshot) -> Result<(), PersistenceError> {
        if snapshot
            .namespaces
            .iter()
            .any(|ns| ns.labels.contains_key("rhaf.lifecycle/intent"))
            && self.fail_create.load(Ordering::Relaxed)
        {
            return Err(PersistenceError::Coordination(
                "creation intent save failed".into(),
            ));
        }
        if snapshot
            .namespaces
            .iter()
            .any(|ns| ns.name == "owned-progressive")
            && self.fail_progressive.swap(false, Ordering::Relaxed)
        {
            return Err(PersistenceError::Coordination(
                "progressive repair save failed".into(),
            ));
        }
        Ok(())
    }

    fn new() -> Self {
        Self {
            saved: Mutex::new(b"{}".to_vec()),
            fail_marker: AtomicBool::new(false),
            fail_create: AtomicBool::new(false),
            fail_progressive: AtomicBool::new(false),
            fail_final: AtomicBool::new(false),
            final_started: Semaphore::new(0),
            final_gate: Mutex::default(),
        }
    }
}

impl PersistenceBackend for Storage {
    fn load(&self) -> Result<RegistrySnapshot, PersistenceError> {
        Ok(serde_json::from_slice(&lock(&self.saved))?)
    }

    fn save(&self, snapshot: &RegistrySnapshot) -> Result<(), PersistenceError> {
        let conventional = snapshot.namespaces.iter().find(|ns| ns.name == "owned-all");
        self.check_recovery_save(snapshot)?;
        if conventional.is_some_and(|ns| {
            ns.labels
                .get("rhaf.lifecycle/state")
                .is_some_and(|state| state == "deleting")
        }) && self.fail_marker.load(Ordering::Relaxed)
        {
            return Err(PersistenceError::Coordination("marker save failed".into()));
        }
        if conventional.is_none() {
            if self.fail_final.load(Ordering::Relaxed) {
                return Err(PersistenceError::Coordination("final save failed".into()));
            }
            if let Some(gate) = lock(&self.final_gate).take() {
                self.final_started.add_permits(1);
                gate.recv_timeout(Duration::from_secs(20))
                    .map_err(|error| PersistenceError::Coordination(error.to_string()))?;
            }
        }
        *lock(&self.saved) = serde_json::to_vec(snapshot)?;
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn dispatch(
    service: &ManagementService,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> http::Response<Vec<u8>> {
    service
        .dispatch(&HttpContext::new(
            method,
            path,
            None,
            body,
            &HeaderMap::new(),
        ))
        .await
}

async fn delete_status(service: &ManagementService) -> StatusCode {
    dispatch(service, "DELETE", ITEM, None).await.status()
}

async fn setup(registry: &RuntimeRegistry) -> Result<ManagementService> {
    let service = service_with_registry(registry.clone());
    let registration = service
        .forwards
        .lifecycle
        .reserve("managed", "owned")
        .await?;
    let mut forward: ForwardEntry = serde_json::from_value(serde_json::json!({
        "name": "managed", "address": "http://example.test/mcp",
    }))?;
    registration.apply_to_forward(&mut forward)?;
    registry
        .try_register_forward(forward)
        .map_err(anyhow::Error::msg)?;
    service.forwards.lifecycle.activate(&registration).await?;
    Ok(service)
}

async fn assert_deleting(service: &ManagementService) -> Result<()> {
    let item = dispatch(service, "GET", ITEM, None).await;
    assert_eq!(item.status(), StatusCode::OK);
    let view: Response<Forward> = serde_json::from_slice(item.body())?;
    assert!(matches!(view.data.state, LifecycleState::Deleting));
    assert_eq!(view.data.address, "http://example.test/mcp");

    let collection = dispatch(service, "GET", COLLECTION, None).await;
    assert_eq!(collection.status(), StatusCode::OK);
    let list: Response<Vec<Forward>> = serde_json::from_slice(collection.body())?;
    assert_eq!(list.data.len(), 1);
    assert!(matches!(list.data[0].state, LifecycleState::Deleting));
    assert_reserved(service).await;
    Ok(())
}

async fn assert_reserved(service: &ManagementService) {
    let create = dispatch(
        service,
        "POST",
        COLLECTION,
        Some(r#"{"name":"new","namespaceBase":"owned","address":"http://example.test/mcp"}"#),
    )
    .await;
    assert_eq!(create.status(), StatusCode::CONFLICT);
    let raw = dispatch(
        service,
        "POST",
        "/api/v1/namespaces",
        Some(r#"{"name":"owned-all"}"#),
    )
    .await;
    assert_eq!(raw.status(), StatusCode::CONFLICT);
    let raw = dispatch(
        service,
        "POST",
        "/api/v1/forwards",
        Some(r#"{"name":"managed","address":"http://127.0.0.1:9/mcp"}"#),
    )
    .await;
    assert_eq!(raw.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn marker_failure_preserves_the_forward_and_reservation() -> Result<()> {
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    let service = setup(&registry).await?;
    register_cleanup_tool(&registry, "discovered", Some("managed"))?;
    registry.flush_persistence(WAIT)?;
    storage.fail_marker.store(true, Ordering::Relaxed);
    assert_eq!(
        delete_status(&service).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(registry.get_forward("managed").is_some());
    assert!(registry.get_namespace("owned-progressive").is_some());
    assert_eq!(
        raw_capability_delete(&service, "tools", "discovered").await,
        StatusCode::CONFLICT
    );
    assert!(registry.get_tool("owned-all", "discovered").is_some());
    assert_deleting(&service).await?;
    storage.fail_marker.store(false, Ordering::Relaxed);
    assert_eq!(delete_status(&service).await, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn final_failure_and_retry_keep_completion_visible_until_acknowledged() -> Result<()> {
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    let service = Arc::new(setup(&registry).await?);
    registry.flush_persistence(WAIT)?;
    storage.fail_final.store(true, Ordering::Relaxed);
    assert_eq!(
        delete_status(&service).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(registry.get_namespace("owned-all").is_none());
    assert!(
        storage
            .load()?
            .namespaces
            .iter()
            .any(|ns| ns.name == "owned-all")
    );
    assert_deleting(&service).await?;

    let (release, gate) = mpsc::channel();
    *lock(&storage.final_gate) = Some(gate);
    storage.fail_final.store(false, Ordering::Relaxed);
    let retry = service.clone();
    let deletion = tokio::spawn(async move { dispatch(&retry, "DELETE", ITEM, None).await });
    tokio::time::timeout(WAIT, storage.final_started.acquire())
        .await??
        .forget();
    assert_deleting(&service).await?;
    assert_eq!(delete_status(&service).await, StatusCode::ACCEPTED);
    release.send(())?;

    assert_completed(&service, &deletion.await?).await
}

async fn assert_completed(
    service: &ManagementService,
    completed: &http::Response<Vec<u8>>,
) -> Result<()> {
    assert_eq!(completed.status(), StatusCode::OK);
    let view: Response<Forward> = serde_json::from_slice(completed.body())?;
    assert!(matches!(view.data.state, LifecycleState::Deleted));
    assert_eq!(
        dispatch(service, "GET", ITEM, None).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(delete_status(service).await, StatusCode::NOT_FOUND);
    let collection = dispatch(service, "GET", COLLECTION, None).await;
    let list: Response<Vec<Forward>> = serde_json::from_slice(collection.body())?;
    assert!(list.data.is_empty());
    let recreated = service
        .forwards
        .lifecycle
        .reserve("managed", "owned")
        .await?;
    assert_ne!(recreated.id(), view.data.registration_id);
    Ok(())
}

#[tokio::test]
async fn final_timeout_keeps_the_reservation_until_a_retry_acknowledges_completion() -> Result<()> {
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    let service = setup(&registry).await?;
    registry.flush_persistence(WAIT)?;
    let (release, gate) = mpsc::channel();
    *lock(&storage.final_gate) = Some(gate);

    assert_eq!(delete_status(&service).await, StatusCode::GATEWAY_TIMEOUT);
    assert!(registry.get_namespace("owned-all").is_none());
    assert_deleting(&service).await?;
    release.send(())?;
    let completed = dispatch(&service, "DELETE", ITEM, None).await;
    assert_completed(&service, &completed).await
}

fn seed_cleanup_inventory(registry: &RuntimeRegistry) -> Result<()> {
    for (name, owner) in [("discovered", Some("managed")), ("unrelated", None)] {
        register_cleanup_tool(registry, name, owner)?;
    }
    registry.register_resource(serde_json::from_value(serde_json::json!({
        "name": "unrelated", "location": "test://fixture", "type": "test",
        "namespace": "owned-all"
    }))?);
    registry.register_prompt(serde_json::from_value(serde_json::json!({
        "name": "unrelated", "namespace": "owned-all"
    }))?);
    registry.register_binding(serde_json::from_value(serde_json::json!({
        "id": "configured", "forwardId": "managed", "origin": "http://example.test",
        "mechanism": {"type": "bearer"}, "secretRefs": ["env:TEST_TOKEN"],
        "allowedPurposes": ["invocation"]
    }))?);
    Ok(())
}

fn register_cleanup_tool(
    registry: &RuntimeRegistry,
    name: &str,
    owner: Option<&str>,
) -> Result<()> {
    registry.register_tool(serde_json::from_value(serde_json::json!({
        "name": name, "description": "test tool", "type": "mcp-forward",
        "uri": "https://example.test/mcp", "inputSchema": {},
        "namespace": "owned-all", "forwardId": owner,
    }))?);
    Ok(())
}

#[tokio::test]
async fn cleanup_removes_owned_capabilities_and_resumes_without_progressive_namespace() -> Result<()>
{
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    let service = setup(&registry).await?;
    seed_cleanup_inventory(&registry)?;
    assert_eq!(delete_status(&service).await, StatusCode::ACCEPTED);
    assert!(registry.get_tool("owned-all", "discovered").is_none());
    assert!(registry.get_tool("owned-all", "unrelated").is_some());
    assert!(registry.get_namespace("owned-progressive").is_none());

    let registry = RuntimeRegistry::with_persistence(storage);
    registry.load_persisted();
    let restarted = service_with_registry(registry.clone());
    let response = dispatch(&restarted, "GET", ITEM, None).await;
    let view: Response<Forward> = serde_json::from_slice(response.body())?;
    assert!(matches!(view.data.state, LifecycleState::Deleting));

    assert_foreign_namespace_conflicts(&restarted, &registry).await?;
    for collection in ["tools", "resources", "prompts"] {
        assert_eq!(
            raw_capability_delete(&restarted, collection, "unrelated").await,
            StatusCode::OK
        );
    }
    assert_eq!(delete_status(&restarted).await, StatusCode::OK);
    assert!(registry.get_binding("configured").is_some());
    Ok(())
}

async fn raw_capability_delete(
    service: &ManagementService,
    collection: &str,
    name: &str,
) -> StatusCode {
    service
        .dispatch(&HttpContext::new(
            "DELETE",
            &format!("/api/v1/{collection}/{name}"),
            Some("namespace=owned-all"),
            None,
            &HeaderMap::new(),
        ))
        .await
        .status()
}

async fn assert_foreign_namespace_conflicts(
    service: &ManagementService,
    registry: &RuntimeRegistry,
) -> Result<()> {
    let mut foreign = registry
        .get_namespace("owned-all")
        .context("deletion marker")?;
    foreign.name = "owned-progressive".into();
    foreign.labels.clear();
    registry
        .try_register_namespace(foreign)
        .map_err(anyhow::Error::msg)?;
    assert_eq!(delete_status(service).await, StatusCode::CONFLICT);
    assert!(registry.get_namespace("owned-progressive").is_some());
    assert!(registry.get_tool("owned-all", "unrelated").is_some());

    assert!(
        registry
            .try_remove_namespace("owned-progressive")
            .map_err(anyhow::Error::msg)?
    );
    Ok(())
}

#[tokio::test]
async fn creation_retries_after_intent_save_fails() -> Result<()> {
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    let service = service_with_registry(registry.clone());
    let request = r#"{"name":"managed","namespaceBase":"owned","address":"http://127.0.0.1:1/mcp","labels":{"a":"1","b":"2"}}"#;
    storage.fail_create.store(true, Ordering::Relaxed);
    let response = dispatch(&service, "POST", COLLECTION, Some(request)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(registry.get_forward("managed").is_none());
    let response = dispatch(&service, "GET", ITEM, None).await;
    let before: Response<Forward> = serde_json::from_slice(response.body())?;

    storage.fail_create.store(false, Ordering::Relaxed);
    let different = request.replace(":1/mcp", ":2/mcp");
    let response = dispatch(&service, "POST", COLLECTION, Some(&different)).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = dispatch(&service, "POST", COLLECTION, Some(request)).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let after: Response<Forward> = serde_json::from_slice(response.body())?;
    assert_eq!(before.data.registration_id, after.data.registration_id);
    assert!(matches!(after.data.state, LifecycleState::Active));
    assert_eq!(storage.load()?.forwards.len(), 1);
    assert_eq!(
        dispatch(&service, "POST", COLLECTION, Some(request))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    Ok(())
}

#[tokio::test]
async fn startup_retries_progressive_namespace_persistence() -> Result<()> {
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    setup(&registry).await?;
    registry
        .try_remove_namespace("owned-progressive")
        .map_err(anyhow::Error::msg)?;
    registry.flush_persistence(WAIT)?;

    let registry = RuntimeRegistry::with_persistence(storage.clone());
    registry.load_persisted();
    let service = service_with_registry(registry.clone());
    let lifecycle = &service.forwards.lifecycle;
    lifecycle.recover(&service.forwards.broker, None).await?;
    storage.fail_progressive.store(true, Ordering::Relaxed);
    lifecycle.repair_presentation().await?;
    assert!(registry.get_namespace("owned-progressive").is_some());
    registry.flush_persistence(WAIT)?;
    assert!(!storage.fail_progressive.load(Ordering::Relaxed));
    let forward = registry
        .get_forward("managed")
        .context("missing conventional forward")?;
    rhaf_portal_core::lifecycle::validate_refresh(&registry, &forward)?;
    let response = dispatch(&service, "GET", ITEM, None).await;
    let view: Response<Forward> = serde_json::from_slice(response.body())?;
    assert!(matches!(view.data.state, LifecycleState::Active));
    assert_eq!(view.data.address, forward.address);
    Ok(())
}

#[tokio::test]
async fn rejected_deletion_keeps_active_registration_after_restart() -> Result<()> {
    let storage = Arc::new(Storage::new());
    let registry = RuntimeRegistry::with_persistence(storage.clone());
    let service = setup(&registry).await?;
    let mut foreign = registry
        .get_namespace("owned-progressive")
        .context("progressive namespace")?;
    foreign.labels.clear();
    registry
        .try_register_namespace(foreign)
        .map_err(anyhow::Error::msg)?;
    registry.flush_persistence(WAIT)?;
    let active = dispatch(&service, "GET", ITEM, None).await;
    assert_eq!(active.status(), StatusCode::OK);
    assert_eq!(delete_status(&service).await, StatusCode::CONFLICT);
    assert_eq!(
        dispatch(&service, "GET", ITEM, None).await.body(),
        active.body()
    );
    registry.flush_persistence(WAIT)?;

    assert_active_after_recovery(storage).await
}

async fn assert_active_after_recovery(storage: Arc<Storage>) -> Result<()> {
    let restored = RuntimeRegistry::with_persistence(storage);
    restored.load_persisted();
    let service = service_with_registry(restored.clone());
    service
        .forwards
        .lifecycle
        .recover(&service.forwards.broker, None)
        .await?;
    let reply = dispatch(&service, "GET", ITEM, None).await;
    let view: Response<Forward> = serde_json::from_slice(reply.body())?;
    assert!(matches!(view.data.state, LifecycleState::Active));
    let forward = restored
        .get_forward("managed")
        .context("conventional forward")?;
    rhaf_portal_core::lifecycle::validate_refresh(&restored, &forward)?;
    Ok(())
}
