use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use praxis_core::config::Config;
use rhaf_portal_core::lifecycle::{Lifecycle, Reservations};
use tokio::sync::Mutex;
use wanaku_feature_audit::persistence::FileAuditPersistence;
use wanaku_feature_tool_handler::config::HandlerDefinition;
use wanaku_infra::credentials::CredentialBroker;
use wanaku_infra::persistence::FilePersistence;
use wanaku_server::app::{App, AppPersistence, AppResources, AppSettings};
use wanaku_types::audit::AuditPersistence;
use wanaku_types::credentials::{CredentialBinding, NormalizedOrigin, ResolverRegistry};
use wanaku_types::governance::{GovernanceConfig, GovernanceConfigError};
use wanaku_types::persistence::{PersistenceBackend, PersistenceError, RegistrySnapshot};
use wanaku_types::registry::{
    DEFAULT_NAMESPACE, ForwardEntry, ForwardRegistry, NamespaceEntry, PromptRegistry,
    ResourceRegistry, ToolRegistry,
};

const ASSEMBLY_ERROR: &str =
    "Wanaku application assembly failed; check bootstrap feature and pipeline configuration";

pub struct PreparedApp {
    pub management: Arc<wanaku_server::management::WanakuManagementService>,
    pub broker: Arc<CredentialBroker>,
    pub audit_sink: Arc<dyn wanaku_infra::credentials::CredentialAuditSink>,
    pub pipelines: praxis_protocol::ListenerPipelines,
}

pub fn prepare(
    args: &Args,
    pipeline: &Config,
    maximum: std::num::NonZeroU64,
) -> Result<(
    PreparedApp,
    Lifecycle,
    Arc<crate::persistence::BootstrapPersistence>,
)> {
    let bootstrap = load_bootstrap(args.wanaku_config.as_deref())?;
    let governance = governance(bootstrap.as_ref())?;
    let (resources, persistence, snapshot) = resources(&args.data_dir)?;
    validate_lifecycle_bootstrap(bootstrap.as_ref(), &snapshot)?;
    let component = rhaf_portal_core::progressive::install(&args.data_dir)?;
    if let Some(path) = &resources.persistence.tool_handlers {
        rhaf_portal_core::progressive::reset_managed_snapshot(path)?;
    }
    let settings = AppSettings {
        pipeline,
        wanaku_config: bootstrap.as_ref(),
        governance,
        plugins_dir: None,
    };
    let assembled = assemble_app(settings, resources, &snapshot)?;
    let (app, lifecycle) =
        activate_progressive(assembled, &persistence, &snapshot, component, maximum)?;
    Ok((app, lifecycle, persistence))
}

fn activate_progressive(
    (app, lifecycle, forwards, seed): AssembledApp,
    persistence: &crate::persistence::BootstrapPersistence,
    snapshot: &RegistrySnapshot,
    component: PathBuf,
    maximum: std::num::NonZeroU64,
) -> Result<(PreparedApp, Lifecycle)> {
    activate_app(&app, persistence, seed)?;
    let management = Arc::new(app.management);
    let lifecycle =
        lifecycle.with_progressive(rhaf_portal_core::progressive::ProgressiveHost::new(
            Arc::clone(&management),
            component,
            maximum,
        ));
    recover(&lifecycle, &app.broker, &app.audit_sink, snapshot, forwards)?;
    Ok((
        PreparedApp {
            management,
            broker: app.broker,
            audit_sink: app.audit_sink,
            pipelines: app.pipelines,
        },
        lifecycle,
    ))
}

type AssembledApp = (
    App,
    Lifecycle,
    Vec<ForwardEntry>,
    Option<Vec<HandlerDefinition>>,
);

pub fn assemble_app(
    settings: AppSettings<'_>,
    mut resources: AppResources,
    retained: &RegistrySnapshot,
) -> Result<AssembledApp> {
    let forwards = startup_forwards(settings.wanaku_config, retained)?;
    let handlers = resources.persistence.tool_handlers.as_deref();
    let (config, seed) = prepare_bootstrap(settings.wanaku_config, handlers, &forwards, retained)?;
    if !retained.forwards.is_empty() {
        stage_retained_forwards(&mut resources.persistence);
    }
    let reservations = Arc::new(Mutex::new(Reservations::default()));
    let mut registered = Ok(());
    let app = App::build_with_filters(
        &AppSettings {
            wanaku_config: config.as_ref(),
            ..settings
        },
        resources,
        |registry| registered = crate::publication::register(registry, &reservations),
    );
    registered.map_err(|_| anyhow::anyhow!("cannot register RHAF tool list filter"))?;
    let app = app.map_err(|_| anyhow::anyhow!(ASSEMBLY_ERROR))?;
    restore_startup_forwards(&app, &forwards, retained)?;
    let lifecycle = Lifecycle::with_reservations(app.registry.clone(), reservations);
    Ok((app, lifecycle, forwards, seed))
}

fn startup_forwards(
    config: Option<&serde_yaml::Value>,
    retained: &RegistrySnapshot,
) -> Result<Vec<ForwardEntry>> {
    let mut forwards = retained.forwards.clone();
    for forward in &mut forwards {
        forward.is_static = false;
    }
    if let Some(config) = config {
        for mut forward in bootstrap_entries::<ForwardEntry>(config, "forwards")? {
            forwards.retain(|saved| saved.name != forward.name);
            forward.is_static = true;
            forwards.push(forward);
        }
    }
    Ok(forwards)
}

pub fn activate_app(
    app: &App,
    persistence: &crate::persistence::BootstrapPersistence,
    seed: Option<Vec<HandlerDefinition>>,
) -> Result<()> {
    // Handler replacement saves synchronously. Publish the namespace registry first.
    persistence.activate(&app.registry)?;
    if let Some(definitions) = seed {
        let body = serde_json::to_string(&definitions)?;
        let headers = http::HeaderMap::new();
        let context = wanaku_types::feature::HttpContext::new(
            "PUT",
            "/api/v1/tool-handlers",
            None,
            Some(&body),
            &headers,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let response = runtime.block_on(app.management.dispatch(&context));
        ensure!(
            response.status().is_success(),
            "cannot activate bootstrap tool handlers"
        );
    }
    Ok(())
}

type PreparedBootstrap = (Option<serde_yaml::Value>, Option<Vec<HandlerDefinition>>);

fn prepare_bootstrap(
    config: Option<&serde_yaml::Value>,
    snapshot_path: Option<&Path>,
    forwards: &[ForwardEntry],
    retained: &RegistrySnapshot,
) -> Result<PreparedBootstrap> {
    let Some(config) = config else {
        return Ok((None, None));
    };
    let mut config = separate_forward_discovery(config, forwards, retained)?;
    let saved = snapshot_path
        .map(read_handler_snapshot)
        .transpose()?
        .flatten();
    let seed = if let Some(saved) = saved {
        validate_handler_namespaces(&config, &saved)?;
        None
    } else if config.get("tool_handlers").is_some() {
        let definitions = bootstrap_entries(&config, "tool_handlers")?;
        validate_handler_bootstrap(&definitions, retained)?;
        validate_handler_namespaces(&config, &definitions)?;
        Some(definitions)
    } else {
        None
    };
    config
        .as_mapping_mut()
        .context(ASSEMBLY_ERROR)?
        .remove("tool_handlers");
    Ok((Some(config), seed))
}

fn read_handler_snapshot(path: &Path) -> Result<Option<Vec<HandlerDefinition>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).context("invalid persisted handler configuration")?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("cannot read persisted handler configuration"),
    }
}

fn validate_handler_namespaces(
    config: &serde_yaml::Value,
    definitions: &[HandlerDefinition],
) -> Result<()> {
    let namespaces = bootstrap_entries::<NamespaceEntry>(config, "namespaces")?;
    ensure!(
        !namespaces
            .iter()
            .filter(|entry| entry.is_virtual())
            .any(|entry| {
                definitions.iter().any(|definition| {
                    crate::management::handler_requires_namespace(definition, &entry.name)
                })
            }),
        "bootstrap cannot make a namespace required by a tool handler virtual"
    );
    Ok(())
}

fn validate_handler_bootstrap(
    definitions: &[HandlerDefinition],
    retained: &RegistrySnapshot,
) -> Result<()> {
    use rhaf_portal_core::lifecycle::is_lifecycle_label;
    ensure!(
        !definitions.iter().any(|definition| {
            let namespace = definition
                .tool
                .namespace
                .as_deref()
                .unwrap_or(DEFAULT_NAMESPACE);
            retained.namespaces.iter().any(|entry| {
                entry.labels.keys().any(|key| is_lifecycle_label(key))
                    && (entry.name == namespace
                        || definition.allowed_namespaces.contains(&entry.name))
            })
        }),
        "bootstrap tool handlers conflict with RHAF lifecycle metadata"
    );
    Ok(())
}

fn stage_retained_forwards(persistence: &mut AppPersistence) {
    if let Some(backend) = persistence.registry.take() {
        persistence.registry = Some(Arc::new(DeferredForwardPersistence { backend }));
    }
}

struct DeferredForwardPersistence {
    backend: Arc<dyn PersistenceBackend>,
}

impl PersistenceBackend for DeferredForwardPersistence {
    fn load(&self) -> Result<RegistrySnapshot, PersistenceError> {
        let mut snapshot = self.backend.load()?;
        // Restore the forwards after assembly, without starting discovery.
        snapshot.forwards.clear();
        Ok(snapshot)
    }

    fn save(&self, snapshot: &RegistrySnapshot) -> Result<(), PersistenceError> {
        self.backend.save(snapshot)
    }
}

fn separate_forward_discovery(
    config: &serde_yaml::Value,
    forwards: &[ForwardEntry],
    retained: &RegistrySnapshot,
) -> Result<serde_yaml::Value> {
    let instances = config
        .get("connector_instances")
        .and_then(serde_yaml::Value::as_sequence);
    let forward_names: HashSet<_> = forwards
        .iter()
        .map(|forward| forward.name.as_str())
        .collect();
    ensure!(
        !instances.into_iter().flatten().any(|instance| {
            instance
                .get("name")
                .and_then(serde_yaml::Value::as_str)
                .is_some_and(|name| forward_names.contains(name))
        }),
        ASSEMBLY_ERROR
    );
    let mut stripped = config.clone();
    let mapping = stripped.as_mapping_mut().context(ASSEMBLY_ERROR)?;
    mapping.remove("forwards");
    let namespaces = bootstrap_entries::<NamespaceEntry>(config, "namespaces")?;
    let implicit = implicit_forward_namespaces(forwards, retained, &namespaces)?;
    if !implicit.is_empty() {
        let mut entries = mapping
            .remove("namespaces")
            .and_then(|value| value.as_sequence().cloned())
            .unwrap_or_default();
        entries.extend(implicit);
        mapping.insert("namespaces".into(), serde_yaml::Value::Sequence(entries));
    }
    Ok(stripped)
}

fn implicit_forward_namespaces(
    forwards: &[ForwardEntry],
    retained: &RegistrySnapshot,
    configured: &[NamespaceEntry],
) -> Result<Vec<serde_yaml::Value>> {
    // Wanaku registers a forward's concrete namespace before it validates
    // virtual members. Keep that order even though Core owns discovery.
    let mut known: HashSet<_> = configured
        .iter()
        .chain(&retained.namespaces)
        .map(|namespace| namespace.name.as_str())
        .chain(std::iter::once(DEFAULT_NAMESPACE))
        .collect();
    forwards
        .iter()
        .filter_map(|forward| forward.namespace.as_deref())
        .filter(|namespace| known.insert(namespace))
        .map(|namespace| {
            serde_yaml::to_value(std::collections::HashMap::from([("name", namespace)]))
        })
        .collect::<std::result::Result<_, _>>()
        .map_err(Into::into)
}

fn restore_startup_forwards(
    app: &App,
    forwards: &[ForwardEntry],
    retained: &RegistrySnapshot,
) -> Result<()> {
    if forwards.is_empty() {
        return Ok(());
    }
    for forward in forwards {
        app.registry
            .try_register_forward(ForwardEntry {
                available: false,
                ..forward.clone()
            })
            .map_err(|_| anyhow::anyhow!(ASSEMBLY_ERROR))?;
        tracing::info!(forward = %forward.name, is_static = forward.is_static, "registered startup forward");
    }
    restore_disabled_entries(app, retained);
    Ok(())
}

pub fn recover(
    lifecycle: &Lifecycle,
    broker: &Arc<CredentialBroker>,
    audit: &Arc<dyn wanaku_infra::credentials::CredentialAuditSink>,
    retained: &RegistrySnapshot,
    forwards: Vec<ForwardEntry>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot create forward discovery runtime")?;
    runtime.block_on(async {
        Box::pin(lifecycle.recover(broker, Some(audit))).await?;
        Box::pin(discover_startup_forwards(
            lifecycle, broker, audit, retained, forwards,
        ))
        .await;
        Ok::<_, rhaf_portal_core::lifecycle::WriteError>(())
    })?;
    lifecycle
        .registry()
        .flush_persistence(std::time::Duration::from_secs(10))
        .context("cannot flush startup discovery")?;
    runtime.block_on(lifecycle.repair_presentation())?;
    Ok(())
}

async fn discover_startup_forwards(
    lifecycle: &Lifecycle,
    broker: &Arc<CredentialBroker>,
    audit: &Arc<dyn wanaku_infra::credentials::CredentialAuditSink>,
    retained: &RegistrySnapshot,
    forwards: Vec<ForwardEntry>,
) {
    use rhaf_portal_core::lifecycle::validate_refresh;
    use rhaf_portal_core::reconnect::{discover_configured_forward, should_discover_at_startup};

    for forward in forwards {
        if validate_refresh(lifecycle.registry(), &forward).is_err()
            || !should_discover_at_startup(lifecycle.registry(), retained, &forward)
        {
            continue;
        }
        tracing::info!(forward = %forward.name, "discovering from forward");
        Box::pin(discover_configured_forward(
            lifecycle.registry(),
            broker,
            audit,
            &forward.name,
        ))
        .await;
    }
}

fn restore_disabled_entries(app: &App, retained: &RegistrySnapshot) {
    let owns_entry = |forward_id: Option<&str>, namespace: Option<&str>| {
        forward_id
            .and_then(|id| app.registry.get_forward(id))
            .is_some_and(|forward| {
                forward.namespace.as_deref() == Some(namespace.unwrap_or(DEFAULT_NAMESPACE))
            })
    };
    app.registry
        .register_tools_unless_taken(disabled_entries(&retained.tools, |entry| {
            !entry.enabled && owns_entry(entry.forward_id.as_deref(), entry.namespace.as_deref())
        }));
    app.registry
        .register_resources_unless_taken(disabled_entries(&retained.resources, |entry| {
            !entry.enabled && owns_entry(entry.forward_id.as_deref(), entry.namespace.as_deref())
        }));
    app.registry
        .register_prompts_unless_taken(disabled_entries(&retained.prompts, |entry| {
            !entry.enabled && owns_entry(entry.forward_id.as_deref(), entry.namespace.as_deref())
        }));
}

fn disabled_entries<T: Clone>(entries: &[T], keep: impl Fn(&T) -> bool) -> Vec<T> {
    entries
        .iter()
        .filter(|entry| keep(entry))
        .cloned()
        .collect()
}

const DIAGNOSTIC_SECTIONS: [&str; 14] = [
    "forwards",
    "namespaces",
    "bindings",
    "llm_connections",
    "typesafe_system_one_connections",
    "opa_connections",
    "evaluators",
    "tool_handlers",
    "action_policy",
    "simulation",
    "governance",
    "audit",
    "plugins",
    "evaluator_startup_failure",
];

#[derive(Debug, Parser)]
#[command(version = crate::VERSION, about = "RHAF Portal Core embedded Wanaku runtime")]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<crate::progressive_cli::Command>,
    /// Internal MCP listener address.
    #[arg(long, default_value = "127.0.0.1:8081")]
    pub mcp_listen: SocketAddr,
    /// Internal management listener address.
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub management_listen: SocketAddr,
    /// Directory for registry and audit state.
    #[arg(long, default_value = "data")]
    pub data_dir: PathBuf,
    /// Optional Wanaku bootstrap YAML file.
    #[arg(long, value_name = "PATH")]
    pub wanaku_config: Option<PathBuf>,
    /// Optional RHAF settings YAML file, separate from Wanaku configuration.
    #[arg(long, value_name = "PATH")]
    pub rhaf_config: Option<PathBuf>,
    /// Maximum drain time during orderly shutdown.
    #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub shutdown_timeout_secs: u64,
}

impl Args {
    pub fn pipeline(&self) -> Result<Config> {
        ensure!(self.mcp_listen.port() != 0, "MCP port must be nonzero");
        ensure!(
            self.management_listen.port() != 0,
            "management port must be nonzero"
        );
        ensure!(
            self.mcp_listen != self.management_listen,
            "listeners must use separate addresses"
        );
        let _mcp = TcpListener::bind(self.mcp_listen).context("MCP listener is unavailable")?;
        let _management = TcpListener::bind(self.management_listen)
            .context("management listener is unavailable")?;
        let mut pipeline = Config::from_yaml(include_str!("pipeline.yaml"))?;
        let listener = pipeline
            .listeners
            .first_mut()
            .context("MCP listener missing")?;
        listener.address = self.mcp_listen.to_string();
        pipeline.shutdown_timeout_secs = self.shutdown_timeout_secs;
        pipeline.validate()?;
        Ok(pipeline)
    }
}

pub fn bind_management(address: SocketAddr) -> Result<TcpListener> {
    TcpListener::bind(address).context("management listener is unavailable")
}

pub fn load_bootstrap(path: Option<&Path>) -> Result<Option<serde_yaml::Value>> {
    let mut defaults = serde_yaml::from_str(include_str!("wanaku-defaults.yaml"))?;
    let Some(path) = path else {
        return Ok(Some(defaults));
    };
    let content = std::fs::read_to_string(path).context("cannot read Wanaku configuration")?;
    let mut config: serde_yaml::Value =
        serde_yaml::from_str(&content).map_err(|error| match error.location() {
            Some(location) => anyhow::anyhow!(
                "invalid Wanaku configuration YAML at line {}, column {}",
                location.line(),
                location.column()
            ),
            None => anyhow::anyhow!("invalid Wanaku configuration YAML"),
        })?;
    ensure!(
        config.is_mapping(),
        "Wanaku configuration must be a YAML mapping"
    );
    validate_unknown_keys(&config)?;
    validate_bootstrap(&config)?;
    crate::feature_config::redact_malformed_sections(&mut config);
    merge_settings(&mut defaults, config);
    Ok(Some(defaults))
}

fn merge_settings(defaults: &mut serde_yaml::Value, configured: serde_yaml::Value) {
    match (defaults, configured) {
        (serde_yaml::Value::Mapping(defaults), serde_yaml::Value::Mapping(configured)) => {
            for (key, value) in configured {
                match defaults.get_mut(&key) {
                    Some(default) => merge_settings(default, value),
                    None => {
                        defaults.insert(key, value);
                    }
                }
            }
        }
        (default, configured) => *default = configured,
    }
}

fn validate_unknown_keys(config: &serde_yaml::Value) -> Result<()> {
    let entries = config
        .as_mapping()
        .context("Wanaku configuration must be a mapping")?;
    for (index, (key, value)) in entries.iter().enumerate() {
        if has_unknown_keys(key, value) {
            let location = unknown_key_location(key, value, index);
            anyhow::bail!("unknown Wanaku configuration keys in {location}");
        }
    }
    Ok(())
}

fn has_unknown_keys(key: &serde_yaml::Value, value: &serde_yaml::Value) -> bool {
    if key.as_str() == Some("evaluators")
        && let Some(mapping) = value.as_mapping()
    {
        if mapping.keys().any(|key| key.as_str() != Some("evaluators")) {
            return true;
        }
        return value
            .get("evaluators")
            .is_some_and(|entries| has_unknown_keys(key, entries));
    }
    let section = serde_yaml::Value::Mapping([(key.clone(), value.clone())].into_iter().collect());
    wanaku_server::config_keys::reject_unknown_keys(&section).is_err()
}

fn unknown_key_location(
    key: &serde_yaml::Value,
    value: &serde_yaml::Value,
    index: usize,
) -> String {
    let Some(section) = key
        .as_str()
        .filter(|section| DIAGNOSTIC_SECTIONS.contains(section))
    else {
        return format!("root entry[{index}]");
    };
    if let Some(entries) = value.as_sequence() {
        for (index, entry) in entries.iter().enumerate() {
            let entry = serde_yaml::Value::Sequence(vec![entry.clone()]);
            if has_unknown_keys(key, &entry) {
                return format!("{section}[{index}]");
            }
        }
    }
    section.to_owned()
}

fn validate_bootstrap(config: &serde_yaml::Value) -> Result<()> {
    if let Some(forwards) = config.get("forwards") {
        let forwards = forwards
            .as_sequence()
            .context("forwards must be a sequence")?;
        for (index, forward) in forwards.iter().enumerate() {
            let forward = serde_yaml::from_value::<ForwardEntry>(forward.clone())
                .map_err(|_| anyhow::anyhow!("invalid forwards[{index}] configuration"))?;
            validate_forward(&forward).with_context(|| format!("forwards[{index}]"))?;
        }
    }
    if let Some(audit) = config.get("audit") {
        serde_yaml::from_value::<wanaku_feature_audit::AuditConfig>(audit.clone())
            .map_err(|_| anyhow::anyhow!("invalid audit configuration"))?;
    }
    if let Some(bindings) = config.get("bindings") {
        let bindings = bindings
            .as_sequence()
            .context("bindings must be a sequence")?;
        for (index, binding) in bindings.iter().enumerate() {
            validate_binding(binding).with_context(|| format!("bindings[{index}]"))?;
        }
    }
    Ok(())
}

fn validate_binding(value: &serde_yaml::Value) -> Result<()> {
    let binding = serde_yaml::from_value::<CredentialBinding>(value.clone())
        .map_err(|_| anyhow::anyhow!("invalid credential binding configuration"))?;
    binding.validate().map_err(|_| {
        anyhow::anyhow!("invalid credential binding mechanism or secret reference count")
    })?;
    let origin = NormalizedOrigin::from_address(binding.origin.as_str())
        .map_err(|_| anyhow::anyhow!("invalid credential binding origin"))?;
    ensure!(
        origin.as_str().starts_with("https://"),
        "credential binding origin must use HTTPS"
    );
    Ok(())
}

fn validate_forward(forward: &ForwardEntry) -> Result<()> {
    NormalizedOrigin::from_address(&forward.address)
        .map_err(|_| anyhow::anyhow!("invalid forward address"))?;
    if let Some(namespace) = &forward.namespace {
        wanaku_types::registry::validate_namespace_name(namespace)
            .map_err(|_| anyhow::anyhow!("invalid forward namespace"))?;
    }
    Ok(())
}

pub fn validate_lifecycle_bootstrap(
    config: Option<&serde_yaml::Value>,
    retained: &RegistrySnapshot,
) -> Result<()> {
    use rhaf_portal_core::lifecycle::{is_lifecycle_label, reservation_base};

    let Some(config) = config else {
        return Ok(());
    };
    let claimed: Vec<_> = retained
        .namespaces
        .iter()
        .filter(|namespace| namespace.labels.keys().any(|key| is_lifecycle_label(key)))
        .collect();
    let namespace_claimed = |name: &str| {
        claimed.iter().any(|entry| {
            entry.name == name
                || reservation_base(entry).is_some_and(|base| {
                    name.strip_suffix("-all") == Some(base)
                        || name.strip_suffix("-progressive") == Some(base)
                })
        })
    };
    validate_bootstrap_namespaces(config, namespace_claimed)?;
    validate_bootstrap_forwards(config, &claimed, &retained.forwards, namespace_claimed)
}

fn validate_bootstrap_namespaces(
    config: &serde_yaml::Value,
    namespace_claimed: impl Fn(&str) -> bool,
) -> Result<()> {
    use rhaf_portal_core::lifecycle::is_lifecycle_label;
    use wanaku_types::registry::NamespaceEntry;

    let namespaces: Vec<NamespaceEntry> = bootstrap_entries(config, "namespaces")?;
    for namespace in namespaces {
        ensure!(
            !namespace.labels.keys().any(|key| is_lifecycle_label(key))
                && !namespace_claimed(&namespace.name)
                && !namespace
                    .members
                    .iter()
                    .flatten()
                    .any(|member| namespace_claimed(member)),
            "bootstrap namespace conflicts with RHAF lifecycle metadata"
        );
    }
    Ok(())
}

fn validate_bootstrap_forwards(
    config: &serde_yaml::Value,
    claimed: &[&wanaku_types::registry::NamespaceEntry],
    retained_forwards: &[ForwardEntry],
    namespace_claimed: impl Fn(&str) -> bool,
) -> Result<()> {
    use rhaf_portal_core::lifecycle::{is_lifecycle_label, reservation_owner};

    let forwards: Vec<ForwardEntry> = bootstrap_entries(config, "forwards")?;
    for forward in forwards {
        ensure!(
            !forward.labels.keys().any(|key| is_lifecycle_label(key))
                && !forward.namespace.as_deref().is_some_and(&namespace_claimed)
                && !claimed
                    .iter()
                    .any(|entry| reservation_owner(entry) == Some(forward.name.as_str()))
                && !retained_forwards
                    .iter()
                    .any(|entry| entry.name == forward.name
                        && entry.labels.keys().any(|key| is_lifecycle_label(key))),
            "bootstrap forward conflicts with RHAF lifecycle metadata"
        );
    }
    Ok(())
}

fn bootstrap_entries<T: serde::de::DeserializeOwned>(
    config: &serde_yaml::Value,
    section: &str,
) -> Result<Vec<T>> {
    config.get(section).map_or_else(
        || Ok(Vec::new()),
        |value| {
            serde_yaml::from_value(value.clone())
                .map_err(|_| anyhow::anyhow!("invalid bootstrap {section} configuration"))
        },
    )
}

#[cfg(test)]
mod lifecycle_bootstrap_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Context as _;
    use rhaf_portal_core::lifecycle::Lifecycle;
    use wanaku_infra::persistence::FilePersistence;
    use wanaku_infra::registry::RuntimeRegistry;

    use super::{
        AppPersistence, NamespaceEntry, PersistenceBackend, RegistrySnapshot, bootstrap_entries,
        prepare_bootstrap, separate_forward_discovery, stage_retained_forwards,
        validate_lifecycle_bootstrap,
    };

    #[test]
    fn bootstrap_discovery_keeps_implicit_virtual_members() -> anyhow::Result<()> {
        let config = serde_yaml::from_str(
            "forwards: [{name: probe, address: 'http://127.0.0.1', namespace: service}]\n\
             namespaces: [{name: combined, members: [service]}]",
        )?;
        let forwards = bootstrap_entries(&config, "forwards")?;
        let config = separate_forward_discovery(&config, &forwards, &Default::default())?;
        assert!(config.get("forwards").is_none());
        let namespaces: Vec<wanaku_types::registry::NamespaceEntry> =
            bootstrap_entries(&config, "namespaces")?;
        assert!(
            namespaces
                .iter()
                .any(|namespace| namespace.name == "service" && !namespace.is_virtual())
        );
        assert!(
            namespaces
                .iter()
                .any(|namespace| namespace.name == "combined"
                    && namespace.members.as_deref() == Some(&["service".to_owned()]))
        );
        Ok(())
    }

    #[test]
    fn bootstrap_discovery_rejects_connector_name_conflict() -> anyhow::Result<()> {
        let config = serde_yaml::from_str(
            "forwards: [{name: probe, address: 'http://127.0.0.1'}]\n\
             connector_instances: [{name: probe}]",
        )?;
        let forwards = bootstrap_entries(&config, "forwards")?;
        assert!(separate_forward_discovery(&config, &forwards, &Default::default()).is_err());
        Ok(())
    }

    #[test]
    fn bootstrap_stages_moves_before_validating_virtual_namespaces() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let backend = Arc::new(FilePersistence::new(directory.path().join("registry.json")));
        let old = serde_yaml::from_str(
            "forwards: [{name: probe, address: 'http://127.0.0.1', namespace: former}]",
        )?;
        let retained = RegistrySnapshot {
            forwards: bootstrap_entries(&old, "forwards")?,
            ..RegistrySnapshot::default()
        };
        backend.save(&retained)?;
        let mut persistence = AppPersistence {
            registry: Some(backend),
            ..AppPersistence::default()
        };
        let config = serde_yaml::from_str(
            "forwards: [{name: probe, address: 'http://127.0.0.1', namespace: current}]\n\
             namespaces: [{name: current}, {name: former, members: [current]}]",
        )?;
        stage_retained_forwards(&mut persistence);
        let backend = persistence.registry.context("registry backend missing")?;
        let registry = RuntimeRegistry::with_persistence(backend);
        registry.load_persisted();
        for namespace in bootstrap_entries::<NamespaceEntry>(&config, "namespaces")? {
            registry
                .try_register_namespace(namespace)
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn bootstrap_preserves_namespace_only_reservations() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let persistence = Arc::new(FilePersistence::new(directory.path().join("registry.json")));
        let registry = RuntimeRegistry::with_persistence(persistence.clone());
        Lifecycle::new(registry.clone())
            .reserve("managed", "owned")
            .await?;
        registry.flush_persistence(Duration::from_secs(5))?;
        let retained = wanaku_types::persistence::PersistenceBackend::load(persistence.as_ref())?;
        for yaml in [
            "forwards: [{name: managed, address: 'http://127.0.0.1'}]",
            "forwards: [{name: other, address: 'http://127.0.0.1', namespace: owned-all}]",
            "namespaces: [{name: owned-progressive}]",
        ] {
            let config = serde_yaml::from_str(yaml)?;
            assert!(validate_lifecycle_bootstrap(Some(&config), &retained).is_err());
        }
        let config = serde_yaml::from_str("namespaces: [{name: unmanaged}]")?;
        validate_lifecycle_bootstrap(Some(&config), &retained)?;
        Ok(())
    }

    #[tokio::test]
    async fn bootstrap_seeds_handlers_only_before_snapshot_exists() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let persistence = Arc::new(FilePersistence::new(directory.path().join("registry.json")));
        let registry = RuntimeRegistry::with_persistence(persistence.clone());
        Lifecycle::new(registry.clone())
            .reserve("managed", "owned")
            .await?;
        registry.flush_persistence(Duration::from_secs(5))?;
        let retained = persistence.load()?;
        let path = directory.path().join("tool-handlers.json");
        let definition = serde_json::json!([{
            "tool": {
                "name": "search", "type": "wasm", "uri": "", "description": "",
                "namespace": "owned-progressive", "inputSchema": {"type": "object"}
            },
            "path": "/components/handler.wasm"
        }]);
        let authored = serde_yaml::to_value(serde_json::json!({"tool_handlers": definition}))?;
        assert!(prepare_bootstrap(Some(&authored), Some(&path), &[], &retained).is_err());
        let empty = serde_yaml::from_str("tool_handlers: []")?;
        let (config, seed) = prepare_bootstrap(Some(&empty), Some(&path), &[], &retained)?;
        let config = config.context("missing bootstrap configuration")?;
        assert!(config.get("tool_handlers").is_none());
        assert_eq!(seed.context("missing handler seed")?.len(), 0);
        std::fs::write(&path, serde_json::to_vec(&definition)?)?;
        let (_, seed) = prepare_bootstrap(Some(&empty), Some(&path), &[], &retained)?;
        assert!(seed.is_none());
        Ok(())
    }
}

#[cfg(test)]
mod handler_restart_tests {
    use std::path::Path;
    use std::time::Duration;

    use anyhow::Result;
    use praxis_core::config::Config;
    use serde_json::json;
    use wanaku_server::app::{App, AppSettings};
    use wanaku_types::registry::ToolRegistry;

    use super::{activate_app, assemble_app, governance, resources};

    #[test]
    fn registry_publish_failure_leaves_seed_available_for_next_boot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path();
        let config = seed_config(path)?;
        let Err(error) = boot(path, &config, true) else {
            anyhow::bail!("bootstrap activated handlers without publishing the registry");
        };
        assert!(
            error
                .to_string()
                .contains("cannot publish bootstrap persistence")
        );
        assert!(!path.join("tool-handlers.json").exists());
        std::fs::remove_dir(path.join("registry.json"))?;
        assert!(
            boot(path, &config, false)?
                .registry
                .get_tool("owner", "example")
                .is_some()
        );
        assert!(
            boot(path, &config, false)?
                .registry
                .get_tool("owner", "example")
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn rejected_grant_conversion_preserves_restart_state() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path();
        let config = seed_config(path)?;
        boot(path, &config, false)?;
        let registry = std::fs::read(path.join("registry.json"))?;
        let handlers = std::fs::read(path.join("tool-handlers.json"))?;
        let conversion = serde_yaml::from_str("namespaces: [{name: grant, members: [owner]}]")?;
        let Err(error) = boot(path, &conversion, false) else {
            anyhow::bail!("bootstrap converted a required grant");
        };
        assert!(
            error
                .to_string()
                .contains("namespace required by a tool handler")
        );
        assert_eq!(std::fs::read(path.join("registry.json"))?, registry);
        assert_eq!(std::fs::read(path.join("tool-handlers.json"))?, handlers);
        assert!(
            boot(path, &config, false)?
                .registry
                .get_tool("owner", "example")
                .is_some()
        );
        Ok(())
    }

    fn seed_config(path: &Path) -> Result<serde_yaml::Value> {
        let component = path.join("component.wat");
        let source = include_str!("../tests/fixtures/handler_result.wat")
            .replace("RESULT_JSON", r"{\22content\22:[]}")
            .replace("RESULT_LENGTH", "14");
        std::fs::write(&component, source)?;
        Ok(serde_yaml::to_value(json!({
            "namespaces": [{"name":"owner"}, {"name":"grant"}],
            "tool_handlers": [{
                "tool": {"name":"example", "description":"", "uri":"wasm:owner/example",
                         "type":"wasm", "namespace":"owner", "inputSchema":{"type":"object"}},
                "path": component,
                "allowed_namespaces": ["grant"]
            }]
        }))?)
    }

    fn boot(path: &Path, config: &serde_yaml::Value, obstruct_registry: bool) -> Result<App> {
        let (resources, persistence, snapshot) = resources(path)?;
        let pipeline = Config::from_yaml(include_str!("pipeline.yaml"))?;
        let (app, _, _, seed) = assemble_app(
            AppSettings {
                pipeline: &pipeline,
                wanaku_config: Some(config),
                governance: governance(Some(config))?,
                plugins_dir: None,
            },
            resources,
            &snapshot,
        )?;
        if obstruct_registry {
            std::fs::create_dir(path.join("registry.json"))?;
        }
        activate_app(&app, &persistence, seed)?;
        // Model an orderly shutdown before the next boot reads the snapshots.
        app.registry.flush_persistence(Duration::from_secs(10))?;
        Ok(app)
    }
}

pub fn governance(root: Option<&serde_yaml::Value>) -> Result<GovernanceConfig> {
    let baseline: serde_yaml::Value = serde_yaml::from_str(include_str!("wanaku-defaults.yaml"))?;
    let governance = root
        .and_then(|value| value.get("governance"))
        .or_else(|| baseline.get("governance"))
        .map(|value| serde_yaml::from_value::<GovernanceConfig>(value.clone()))
        .transpose()
        .map_err(|_| {
            anyhow::anyhow!(
                "invalid governance configuration; check default and namespaces posture field types"
            )
        })?
        .unwrap_or_default();
    governance.validate().map_err(|error| match error {
        GovernanceConfigError::DisabledReasonRequired { .. } => anyhow::anyhow!(
            "invalid governance configuration: disabled_reason must be nonempty for disabled scopes"
        ),
        GovernanceConfigError::EmptyNamespace => anyhow::anyhow!(
            "invalid governance.namespaces configuration: namespace must not be empty"
        ),
    })?;
    Ok(governance)
}

pub fn lock_data_directory(directory: &Path) -> Result<File> {
    create_data_directory(directory)?;
    // Keep this inode in place. Removing it permits two processes to lock different files.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".lock"))
        .context("cannot open data directory lock")?;
    lock.try_lock()
        .context("data directory is already in use or cannot be locked")?;
    Ok(lock)
}

fn create_data_directory(directory: &Path) -> Result<()> {
    let missing_parents: Vec<_> = directory
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty() && !path.is_dir())
        .filter_map(Path::parent)
        .collect();
    std::fs::create_dir_all(directory).context("cannot create data directory")?;
    // Flush the directory entries that make a new data directory reachable.
    for parent in missing_parents.into_iter().rev() {
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .context("cannot sync parent of data directory")?;
    }
    Ok(())
}

pub fn resources(
    directory: &Path,
) -> Result<(
    AppResources,
    Arc<crate::persistence::BootstrapPersistence>,
    RegistrySnapshot,
)> {
    validate_directory(directory)?;
    let registry = Arc::new(FilePersistence::new(directory.join("registry.json")));
    let snapshot = registry
        .load()
        .map_err(|_| anyhow::anyhow!("cannot load persisted registry"))?;
    let audit = Arc::new(FileAuditPersistence::new(
        directory.join("audit-events.json"),
    ));
    audit
        .load()
        .map_err(|_| anyhow::anyhow!("cannot load persisted audit events"))?;
    let persistence = Arc::new(crate::persistence::BootstrapPersistence::new(directory)?);
    let resolvers = ResolverRegistry::new()
        .with_resolver(Arc::new(crate::credentials::HttpsEnvResolver::new()));
    Ok((
        AppResources {
            persistence: AppPersistence {
                tool_handlers: Some(directory.join("tool-handlers.json")),
                registry: Some(persistence.clone()),
                audit: Some(persistence.clone()),
                ..AppPersistence::default()
            },
            broker: Arc::new(CredentialBroker::new(resolvers)),
        },
        persistence,
        snapshot,
    ))
}

fn validate_directory(directory: &Path) -> Result<()> {
    std::fs::create_dir_all(directory).context("cannot create data directory")?;
    for filename in ["registry.json", "audit-events.json", "tool-handlers.json"] {
        validate_snapshot_path(&directory.join(filename))
            .with_context(|| format!("invalid persistence snapshot path {filename}"))?;
    }
    let mut probe =
        tempfile::NamedTempFile::new_in(directory).context("data directory is not writable")?;
    probe
        .write_all(b"RHAF storage probe")
        .context("cannot write data directory")?;
    probe
        .as_file()
        .sync_all()
        .context("cannot sync data directory")?;
    probe.close().context("cannot remove storage probe")?;
    for filename in [
        "registry.json.tmp",
        "audit-events.json.tmp",
        "tool-handlers.json.tmp",
    ] {
        validate_temporary_file(&directory.join(filename))
            .with_context(|| format!("cannot write persistence temporary file {filename}"))?;
    }
    Ok(())
}

fn validate_snapshot_path(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(metadata.is_file(), "snapshot path must be a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn validate_temporary_file(path: &Path) -> Result<()> {
    match File::create_new(path) {
        Ok(file) => {
            file.sync_all()?;
            drop(file);
            std::fs::remove_file(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                std::fs::symlink_metadata(path)?.is_file(),
                "temporary path must be a regular file"
            );
            OpenOptions::new().write(true).open(path)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{governance, load_bootstrap, resources};
    use anyhow::Result;

    #[test]
    fn rejects_corrupt_persisted_state() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for filename in ["registry.json", "audit-events.json"] {
            let path = directory.path().join(filename);
            std::fs::write(&path, "invalid JSON")?;
            assert!(resources(directory.path()).is_err());
            std::fs::remove_file(path)?;
        }
        assert!(resources(directory.path()).is_ok());
        Ok(())
    }

    #[test]
    fn rejects_invalid_bootstrap_and_unknown_keys() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for invalid in [
            "governance: [",
            "[governance]",
            "unknown_setting: true",
            "forwards: [{name: missing-address}]",
            "forwards: [{name: invalid-address, address: 'ftp://host/mcp'}]",
            "forwards: [{name: invalid-namespace, address: 'http://host/mcp', namespace: Bad_NS}]",
            "bindings: false",
            "audit: {max_records: invalid}",
        ] {
            std::fs::write(file.path(), invalid)?;
            assert!(load_bootstrap(Some(file.path())).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_governance() -> Result<()> {
        let root = serde_yaml::from_str("governance: {default: {mode: disabled}}")?;
        assert!(governance(Some(&root)).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod safety_tests {
    use super::{load_bootstrap, lock_data_directory};
    use anyhow::{Result, bail};

    #[test]
    fn directory_lock_prevents_overlapping_owners_and_releases_on_drop() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let data = directory.path().join("new").join("data");
        let first = lock_data_directory(&data)?;
        assert!(lock_data_directory(&data).is_err());
        drop(first);
        let second = lock_data_directory(&data)?;
        assert!(data.join(".lock").is_file());
        assert!(lock_data_directory(&data).is_err());
        drop(second);
        assert!(lock_data_directory(&data).is_ok());
        Ok(())
    }

    #[test]
    fn diagnostics_locate_bad_entries_without_disclosing_values_or_unknown_keys() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for (input, expected) in [
            (
                "forwards: [{name: valid, address: 'http://host/mcp'}, {name: HIDDEN, address: 'ftp://HIDDEN'}]",
                "forwards[1]",
            ),
            ("bindings: [{id: HIDDEN}]", "bindings[0]"),
            (
                "namespaces: [{name: portal, HIDDEN: HIDDEN}]",
                "namespaces[0]",
            ),
            (
                "forwards: [{name: HIDDEN, address: 'http://host/mcp', HIDDEN: HIDDEN}]",
                "forwards[0]",
            ),
            ("HIDDEN: HIDDEN", "root entry[0]"),
            ("governance: [HIDDEN", "line 2, column 1"),
        ] {
            std::fs::write(file.path(), input)?;
            let Err(error) = load_bootstrap(Some(file.path())) else {
                bail!("invalid input accepted")
            };
            let diagnostic = format!("{error:#}");
            assert!(diagnostic.contains(expected), "{diagnostic}");
            assert!(!diagnostic.contains("HIDDEN"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod resource_tests {
    use super::{Args, bind_management, resources, validate_temporary_file};
    use anyhow::{Result, bail};
    use std::net::TcpListener;

    #[test]
    fn actual_management_bind_rejects_occupation_after_preflight() -> Result<()> {
        for _ in 0..16 {
            let attempt = management_bind_after_preflight();
            match attempt {
                Ok(()) => return Ok(()),
                Err(error) if is_address_in_use(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        bail!("could not reserve listener test ports after bounded retries")
    }

    fn is_address_in_use(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
    }

    fn management_bind_after_preflight() -> Result<()> {
        let mcp = TcpListener::bind("127.0.0.1:0")?;
        let management = TcpListener::bind("127.0.0.1:0")?;
        let args = Args {
            command: None,
            mcp_listen: mcp.local_addr()?,
            management_listen: management.local_addr()?,
            data_dir: "unused".into(),
            wanaku_config: None,
            rhaf_config: None,
            shutdown_timeout_secs: 1,
        };
        drop((mcp, management));
        args.pipeline()?;
        let competing = TcpListener::bind(args.management_listen)?;
        assert!(bind_management(args.management_listen).is_err());
        drop(competing);
        let owned = bind_management(args.management_listen)?;
        assert!(TcpListener::bind(args.management_listen).is_err());
        drop(owned);
        Ok(())
    }

    #[test]
    fn rejects_directories_at_native_temporary_paths() -> Result<()> {
        for filename in ["registry.json.tmp", "audit-events.json.tmp"] {
            let directory = tempfile::tempdir()?;
            std::fs::create_dir_all(directory.path().join(filename))?;
            let Err(error) = resources(directory.path()) else {
                bail!("directory accepted as persistence temporary file")
            };
            assert!(format!("{error:#}").contains(filename));
        }
        Ok(())
    }

    #[test]
    fn temporary_path_validation_preserves_existing_contents() -> Result<()> {
        let temporary = tempfile::NamedTempFile::new()?;
        std::fs::write(temporary.path(), "existing temporary contents")?;
        validate_temporary_file(temporary.path())?;
        assert_eq!(
            std::fs::read_to_string(temporary.path())?,
            "existing temporary contents"
        );
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod snapshot_tests {
    use anyhow::Result;

    #[test]
    fn rejects_snapshot_fifos_before_loading() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for filename in ["registry.json", "audit-events.json"] {
            let fifo = directory.path().join(filename);
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR)?;
            assert!(super::validate_snapshot_path(&fifo).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod baseline_tests {
    use super::load_bootstrap;
    use anyhow::{Context, Result};

    #[test]
    fn shipped_baseline_is_open_audit_with_native_redaction() -> Result<()> {
        use wanaku_types::governance::{
            AuditLevel, EnforcementMode, FailureBehavior, NoMatchBehavior,
        };

        let config = load_bootstrap(None)?.context("baseline missing")?;
        super::validate_unknown_keys(&config)?;
        let governance = super::governance(Some(&config))?;
        assert!(governance.namespaces.is_empty());
        assert_eq!(governance.default.mode, EnforcementMode::Audit);
        assert_eq!(governance.default.no_match, NoMatchBehavior::Allow);
        assert_eq!(governance.default.on_failure, FailureBehavior::Allow);
        assert_eq!(governance.default.audit_level, AuditLevel::Basic);
        assert_eq!(super::governance(None)?, governance);
        let audit: wanaku_feature_audit::AuditConfig =
            serde_yaml::from_value(config["audit"].clone())?;
        assert!(!audit.capture_payloads);
        assert!(!audit.ingestion_enabled);
        assert!(audit.include_default_redaction_rules);
        Ok(())
    }

    #[test]
    fn partial_overrides_preserve_baseline_and_keep_rhaf_keys_separate() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "governance: {default: {no_match: deny}}\naudit: {max_records: 5}",
        )?;
        let config = load_bootstrap(Some(file.path()))?.context("bootstrap missing")?;
        let governance = super::governance(Some(&config))?;
        assert_eq!(
            governance.default.mode,
            wanaku_types::governance::EnforcementMode::Audit
        );
        assert_eq!(
            governance.default.no_match,
            wanaku_types::governance::NoMatchBehavior::Deny
        );
        assert_eq!(config["audit"]["max_records"].as_u64(), Some(5));
        assert_eq!(config["audit"]["capture_payloads"].as_bool(), Some(false));
        std::fs::write(file.path(), "search: {max_results: 5}")?;
        assert!(load_bootstrap(Some(file.path())).is_err());
        Ok(())
    }

    #[test]
    fn accepts_environment_backed_https_bindings() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "bindings:\n- id: fixture-token\n  forwardId: fixture\n  origin: https://fixture.example:443\n  mechanism: {type: bearer}\n  secretRefs: [env:RHAF_FIXTURE_TOKEN]\n  allowedPurposes: [discovery, invocation]\n",
        )?;
        let config = load_bootstrap(Some(file.path()))?.context("bootstrap missing")?;
        assert_eq!(
            config["bindings"][0]["secretRefs"][0].as_str(),
            Some("env:RHAF_FIXTURE_TOKEN")
        );
        Ok(())
    }
}

#[cfg(test)]
mod configuration_tests {
    use super::load_bootstrap;
    use anyhow::{Context, Result, bail};

    #[test]
    fn bootstrap_preserves_virtual_namespace_memberships() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "namespaces: [{name: backend}, {name: portal, members: [backend]}]",
        )?;
        let config = load_bootstrap(Some(file.path()))?.context("bootstrap missing")?;
        assert_eq!(
            config["namespaces"][1]["members"][0].as_str(),
            Some("backend")
        );
        Ok(())
    }

    #[test]
    fn evaluator_mapping_rejects_unknown_keys_and_preserves_supported_form() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "evaluators: {evalutors: []}\nevaluator_startup_failure: deny",
        )?;
        assert!(load_bootstrap(Some(file.path())).is_err());
        std::fs::write(file.path(), "evaluators: {evaluators: []}")?;
        assert!(load_bootstrap(Some(file.path())).is_ok());
        Ok(())
    }

    #[test]
    fn plaintext_binding_origin_has_safe_indexed_diagnostic() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let config = "bindings:\n- id: HIDDEN\n  forwardId: HIDDEN\n  origin: http://HIDDEN\n  mechanism: {type: bearer}\n  secretRefs: [env:HIDDEN]\n  allowedPurposes: [discovery]\n";
        std::fs::write(file.path(), config)?;
        let Err(error) = load_bootstrap(Some(file.path())) else {
            bail!("plaintext binding accepted")
        };
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("bindings[0]"));
        assert!(diagnostic.contains("HTTPS"));
        assert!(!diagnostic.contains("HIDDEN"));
        Ok(())
    }
}
