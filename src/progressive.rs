//! Bind the bundled component through the Wanaku host used by the MCP pipeline.

use std::io::Write;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rhaf_api::models::Response;
use serde_json::Value;
use wanaku_feature_tool_handler::config::HandlerDefinition;
use wanaku_feature_tool_handler::state::RECONCILE_METHOD;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_server::management::WanakuManagementService;
use wanaku_types::feature::HttpContext;
use wanaku_types::registry::{ToolEntry, ToolRegistry};

use crate::lifecycle::{LifecycleError, Registration};

pub const GENERATED_OWNER: &str = "rhaf.lifecycle/generated-binding";
pub const GENERATED_TEMPLATE: &str = "progressive";
const HANDLERS: &str = "/api/v1/tool-handlers";

pub struct ProgressiveHost {
    management: Arc<WanakuManagementService>,
    component: PathBuf,
    maximum: NonZeroU64,
}

impl ProgressiveHost {
    pub const fn new(
        management: Arc<WanakuManagementService>,
        component: PathBuf,
        maximum: NonZeroU64,
    ) -> Self {
        Self {
            management,
            component,
            maximum,
        }
    }

    pub(crate) async fn attach(
        &self,
        registry: &RuntimeRegistry,
        registration: &Registration,
    ) -> Result<(), LifecycleError> {
        let mut current = self.list().await?;
        let namespace = registration.progressive_namespace();
        let owner = registration.id();
        let desired = bindings(registration.base(), &self.component, self.maximum, owner);
        let existing: Vec<_> = current
            .iter()
            .filter(|binding| owned(binding, &namespace, owner))
            .collect();
        if existing.len() == desired.len()
            && desired.iter().all(|desired| {
                existing.iter().any(|existing| {
                    let mut desired = desired.clone();
                    desired.tool.id.clone_from(&existing.tool.id);
                    same_binding(&desired, existing)
                        && registry
                            .get_tool(&namespace, &desired.tool.name)
                            .is_some_and(|tool| tool.id == desired.tool.id)
                })
            })
        {
            return Ok(());
        }
        current.retain(|binding| !owned(binding, &namespace, owner));
        current.extend(desired);
        self.replace(&current).await
    }

    pub(crate) async fn detach(&self, registration: &Registration) -> Result<(), LifecycleError> {
        let mut current = self.list().await?;
        let count = current.len();
        let namespace = registration.progressive_namespace();
        current.retain(|binding| !owned(binding, &namespace, registration.id()));
        if current.len() == count {
            return Ok(());
        }
        self.replace(&current).await
    }

    async fn list(&self) -> Result<Vec<HandlerDefinition>, LifecycleError> {
        let response = self.dispatch("GET", None).await;
        if !response.status().is_success() {
            return Err(handler_error());
        }
        serde_json::from_slice::<Response<Vec<HandlerDefinition>>>(response.body())
            .map(|response| response.data)
            .map_err(|_| handler_error())
    }

    async fn replace(&self, definitions: &[HandlerDefinition]) -> Result<(), LifecycleError> {
        let body = serde_json::to_string(definitions).map_err(|_| handler_error())?;
        self.dispatch(RECONCILE_METHOD, Some(&body))
            .await
            .status()
            .is_success()
            .then_some(())
            .ok_or_else(handler_error)
    }

    async fn dispatch(&self, method: &str, body: Option<&str>) -> http::Response<Vec<u8>> {
        let headers = http::HeaderMap::new();
        self.management
            .dispatch(&HttpContext::new(method, HANDLERS, None, body, &headers))
            .await
    }
}

pub fn same_binding(left: &HandlerDefinition, right: &HandlerDefinition) -> bool {
    serde_json::to_value(left)
        .is_ok_and(|value| serde_json::to_value(right).is_ok_and(|other| value == other))
}

fn owned(binding: &HandlerDefinition, namespace: &str, owner: &str) -> bool {
    binding.tool.namespace.as_deref() == Some(namespace)
        && binding
            .tool
            .labels
            .get(GENERATED_OWNER)
            .is_some_and(|id| id == owner)
}

const fn handler_error() -> LifecycleError {
    LifecycleError::Attachment
}

pub fn install(directory: &Path) -> Result<PathBuf> {
    let directory = directory.canonicalize()?;
    let path = directory.join("rhaf_progressive.wasm");
    let component = include_bytes!(concat!(
        env!("OUT_DIR"),
        "/wasm32-wasip2/release/rhaf_progressive.wasm"
    ));
    write_atomic(&path, component)?;
    Ok(path)
}

/// Managed bindings are derived from the durable lifecycle reservation. Load
/// only independently configured bindings before reconciling registrations.
pub fn reset_managed_snapshot(path: &Path) -> Result<()> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("cannot read handler snapshot"),
    };
    let mut definitions: Vec<HandlerDefinition> =
        serde_json::from_slice(&bytes).context("invalid persisted handler configuration")?;
    let count = definitions.len();
    definitions.retain(|binding| !binding.tool.labels.contains_key(GENERATED_OWNER));
    if definitions.len() != count {
        write_atomic(path, &serde_json::to_vec_pretty(&definitions)?)?;
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing parent directory")?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
pub fn bindings(
    base: &str,
    component: &Path,
    maximum: NonZeroU64,
    owner: &str,
) -> [HandlerDefinition; 3] {
    let progressive = format!("{base}-progressive");
    let conventional = format!("{base}-all");
    tool_schemas(maximum).map(|(name, description, schema)| {
        let mut allowed = vec![conventional.clone()];
        if name == "search" {
            allowed.push(progressive.clone());
        }
        HandlerDefinition {
            tool: ToolEntry {
                name: name.to_owned(),
                description: description.to_owned(),
                uri: format!("wasm:{progressive}/{name}"),
                type_: "wasm".to_owned(),
                input_schema: schema,
                mcp: Default::default(),
                labels: [(GENERATED_OWNER.to_owned(), owner.to_owned())].into(),
                id: None,
                namespace: Some(progressive.clone()),
                forward_id: None,
                enabled: true,
            },
            path: component.to_path_buf(),
            allowed_namespaces: allowed,
            limits: Default::default(),
        }
    })
}

fn tool_schemas(maximum: NonZeroU64) -> [(&'static str, &'static str, Value); 3] {
    [
        (
            "search",
            "Search enabled tools",
            rhaf_progressive::search_schema(maximum),
        ),
        (
            "describe",
            "Describe a tool by its original name",
            rhaf_progressive::describe_schema(),
        ),
        (
            "invoke",
            "Invoke a tool by its original name",
            rhaf_progressive::invoke_schema(),
        ),
    ]
}
