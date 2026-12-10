pub(crate) mod discovery;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pingora_core::server::ShutdownWatch;
use pingora_core::services::background::BackgroundService;
use tokio::time::Instant;
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Event, Metadata, Subscriber};
use wanaku_infra::credentials::{CredentialAuditSink, CredentialBroker};
use wanaku_infra::mcp_client::McpClientError;
use wanaku_infra::registry::{
    DiscoveredForward, ForwardDiscoveryRequest, ForwardPublicationError, PublishedForwardUpdate,
    RuntimeRegistry,
};
use wanaku_types::credentials::{CredentialBinding, CredentialPurpose};
use wanaku_types::persistence::RegistrySnapshot;
use wanaku_types::registry::{BindingRegistry, ForwardEntry, ForwardRegistry};

use self::discovery::{DiscoveryFailure, REDACTED_AUTH_PREFIX, discover};
use crate::lifecycle::{Lifecycle, validate_refresh};

const PUBLICATION_TARGET: &str = "wanaku_server::management::handlers";
const MAX_RETRY_MULTIPLIER: u32 = 32;
const DISCOVERY_URL: &str = "[redacted]";
const TRANSPORT_TARGET: &str = "rmcp::transport::worker";

type BindingSnapshot = HashMap<String, Option<CredentialBinding>>;
type ProbeResult = (
    ForwardDiscoveryRequest,
    Result<DiscoveredForward, DiscoveryFailure>,
    bool,
);

pub struct Reconnect {
    pub lifecycle: Lifecycle,
    pub broker: Arc<CredentialBroker>,
    pub audit_sink: Arc<dyn CredentialAuditSink>,
    pub interval: Duration,
}

struct Retry {
    forward: ForwardEntry,
    bindings: BindingSnapshot,
    schedule: Schedule,
}

enum Schedule {
    Paused,
    Backoff { finished: Instant, multiplier: u32 },
}

impl Retry {
    const fn paused(forward: ForwardEntry, bindings: BindingSnapshot) -> Self {
        Self {
            forward,
            bindings,
            schedule: Schedule::Paused,
        }
    }

    fn matches(&self, forward: &ForwardEntry, bindings: &BindingSnapshot) -> bool {
        self.forward.address == forward.address
            && self.forward.namespace == forward.namespace
            && self.forward.labels == forward.labels
            && self.forward.credential_bindings == forward.credential_bindings
            && self.bindings == *bindings
    }

    fn ready(&self, now: Instant, interval: Duration) -> bool {
        match self.schedule {
            Schedule::Paused => false,
            Schedule::Backoff {
                finished,
                multiplier,
            } => now.duration_since(finished) >= interval.saturating_mul(multiplier),
        }
    }
}

fn auth_failure(forward: &ForwardEntry) -> bool {
    let Some(message) = forward.status_message.as_deref() else {
        return false;
    };
    // Older startup and management publishers expose only the display message.
    let required = McpClientError::AuthRequired {
        url: DISCOVERY_URL.to_owned(),
    }
    .to_string();
    let scope = McpClientError::InsufficientScope {
        url: DISCOVERY_URL.to_owned(),
    }
    .to_string();
    let has_discovery_binding = forward.binding_for(CredentialPurpose::Discovery).is_some();
    message.starts_with(REDACTED_AUTH_PREFIX)
        || message == scope
        || message == required
        || (!has_discovery_binding
            && message.strip_prefix(&required)
                == Some(". Add a credential binding for discovery to this forward in wanaku.yaml"))
        || (has_discovery_binding
            && (matches_redacted_diagnostic(message, &required)
                || matches_redacted_diagnostic(message, &scope))
            && !matches_legacy_transient(message))
}

fn matches_legacy_transient(message: &str) -> bool {
    [
        McpClientError::Connection {
            url: DISCOVERY_URL.to_owned(),
            message: "MCP handshake failed".to_owned(),
        },
        McpClientError::Timeout {
            url: DISCOVERY_URL.to_owned(),
        },
    ]
    .iter()
    .any(|error| matches_redacted_diagnostic(message, &error.to_string()))
}

fn matches_redacted_diagnostic(message: &str, expected: &str) -> bool {
    const PLACEHOLDER: &str = "<redacted>";
    let Some((prefix, rest)) = message.split_once(PLACEHOLDER) else {
        return false;
    };
    // Match only a recognizable diagnostic. A fully redacted legacy status
    // requires one typed probe because it can also represent a transient error.
    if prefix.is_empty() && rest.is_empty() {
        return false;
    }
    let Some(mut remaining) = expected.strip_prefix(prefix) else {
        return false;
    };
    let mut literals = rest.split(PLACEHOLDER).peekable();
    while let Some(literal) = literals.next() {
        let Some(gap) = remaining.get(1..) else {
            return false;
        };
        if literals.peek().is_none() {
            return gap.ends_with(literal);
        }
        let Some((_, tail)) = gap.split_once(literal) else {
            return false;
        };
        remaining = tail;
    }
    false
}

/// Keep restored denials paused while their referenced binding definitions match.
#[doc(hidden)]
pub fn should_discover_at_startup(
    registry: &RuntimeRegistry,
    snapshot: &RegistrySnapshot,
    forward: &ForwardEntry,
) -> bool {
    forward.is_static
        || forward.available
        || !auth_failure(forward)
        || forward.credential_bindings.values().any(|id| {
            let saved = snapshot.bindings.iter().find(|binding| &binding.id == id);
            let current = registry.get_binding(id).map(|mut binding| {
                // Wanaku assigns a fresh cache identity when it loads a binding.
                binding.cache_generation = saved.map_or(0, |binding| binding.cache_generation);
                binding
            });
            current.as_ref() != saved
        })
}

fn referenced_bindings(registry: &RuntimeRegistry, forward: &ForwardEntry) -> BindingSnapshot {
    forward
        .credential_bindings
        .values()
        .map(|id| (id.clone(), registry.get_binding(id)))
        .collect()
}

fn begin_refresh(
    registry: &RuntimeRegistry,
    name: &str,
) -> Option<(ForwardDiscoveryRequest, BindingSnapshot)> {
    let request = registry.begin_forward_refresh(name)?;
    let target = request.target();
    if target.available || validate_refresh(registry, target).is_err() {
        return None;
    }
    let bindings = referenced_bindings(registry, target);
    Some((request, bindings))
}

impl Reconnect {
    async fn refresh_unavailable(&self, retries: &mut HashMap<String, Retry>) {
        let forwards = self.lifecycle.commit(ForwardRegistry::list_forwards).await;
        let mut next = HashMap::new();
        for forward in forwards.into_iter().filter(|forward| !forward.available) {
            let previous = retries.remove(&forward.name);
            if let Some(retry) = Box::pin(self.refresh(&forward.name, previous)).await {
                next.insert(forward.name, retry);
            }
        }
        *retries = next;
    }

    async fn refresh(&self, name: &str, previous: Option<Retry>) -> Option<Retry> {
        let (request, bindings) = self
            .lifecycle
            .commit(|registry| begin_refresh(registry, name))
            .await?;
        let target = request.target();
        let unchanged = previous
            .as_ref()
            .filter(|retry| retry.matches(target, &bindings));
        let same_configuration = previous.is_none() || unchanged.is_some();
        // Adopt an auth failure that startup or management already logged.
        if same_configuration && auth_failure(target) {
            return Some(Retry::paused(target.clone(), bindings));
        }
        if unchanged.is_some_and(|retry| {
            let status_changed = retry.forward.status_message != target.status_message;
            let replaced_denial = matches!(retry.schedule, Schedule::Paused) && status_changed;
            !replaced_denial && !retry.ready(Instant::now(), self.interval)
        }) {
            return previous;
        }

        let Some((forward, denied)) = Box::pin(self.probe(request, same_configuration)).await
        else {
            return previous;
        };
        (!forward.available).then(|| Retry {
            schedule: next_schedule(denied, unchanged),
            forward,
            bindings,
        })
    }

    async fn probe(
        &self,
        request: ForwardDiscoveryRequest,
        same_configuration: bool,
    ) -> Option<(ForwardEntry, bool)> {
        let result = Box::pin(self.discover_on_worker(request)).await?;
        Box::pin(publish_probe(&self.lifecycle, result, same_configuration)).await
    }

    async fn discover_on_worker(&self, request: ForwardDiscoveryRequest) -> Option<ProbeResult> {
        let broker = Arc::clone(&self.broker);
        let audit = Arc::clone(&self.audit_sink);
        let subscriber = Dispatch::default();
        // The rmcp worker is a spawned task. A thread-scoped dispatcher on a
        // current-thread runtime also covers its polls, without affecting
        // concurrent tool calls or management discovery.
        tokio::task::spawn_blocking(move || {
            discover_with_transport_logs(&broker, Some(audit.as_ref()), request, subscriber)
        })
        .await
        .inspect_err(|error| tracing::warn!(%error, "forward discovery task failed"))
        .ok()
    }
}

async fn publish_probe(
    lifecycle: &Lifecycle,
    (request, result, transport_failed): ProbeResult,
    same_configuration: bool,
) -> Option<(ForwardEntry, bool)> {
    let commit = lifecycle.commit_guard().await;
    if commit.deletion_pending(&request.target().name) {
        return None;
    }
    let registry = lifecycle.registry();
    let denied = result.as_ref().is_err_and(|failure| failure.denied);
    validate_refresh(registry, request.target()).ok()?;
    if let Err(error) = Box::pin(lifecycle.repair_refresh(request.target())).await {
        tracing::warn!(%error, "cannot repair progressive facade during refresh");
        return None;
    }
    let previous_status = request.target().status_message.clone();
    // Wanaku checks the request generation before publishing either outcome.
    let published = registry
        .publish_forward_discovery(request, result.map_err(|failure| failure.message))
        .ok()?;
    let repeated = same_configuration && previous_status == published.forward.status_message;
    log_status(&published.forward, repeated, transport_failed && !denied);
    Some((published.forward, denied))
}

/// Discover and publish for callers that already serialize registry writes.
#[doc(hidden)]
pub async fn discover_and_publish(
    request: ForwardDiscoveryRequest,
    broker: &CredentialBroker,
    audit_sink: Option<&dyn CredentialAuditSink>,
) -> Result<PublishedForwardUpdate, ForwardPublicationError> {
    let registry = request.registry().clone();
    let result = Box::pin(discover(broker, audit_sink, &request)).await;
    publish_discovery(
        &registry,
        request,
        result.map_err(|failure| failure.message),
    )
}

/// Probe one registered bootstrap forward after its credential bindings load.
#[doc(hidden)]
pub async fn discover_configured_forward(
    registry: &RuntimeRegistry,
    broker: &Arc<CredentialBroker>,
    audit: &Arc<dyn CredentialAuditSink>,
    name: &str,
) {
    let Some(request) = registry.begin_forward_refresh(name) else {
        return;
    };
    if validate_refresh(registry, request.target()).is_err() {
        return;
    }
    if let Ok(probe) = discover_at_startup(broker, Some(audit), request).await {
        let (request, result, _) = *probe;
        publish_startup_discovery(registry, request, result);
    }
}

pub(crate) async fn discover_at_startup(
    broker: &Arc<CredentialBroker>,
    audit: Option<&Arc<dyn CredentialAuditSink>>,
    request: ForwardDiscoveryRequest,
) -> Result<Box<ProbeResult>, tokio::task::JoinError> {
    if request
        .target()
        .binding_for(CredentialPurpose::Discovery)
        .is_none()
    {
        let result = Box::pin(discover(broker, audit.map(Arc::as_ref), &request)).await;
        return Ok(Box::new((request, result, false)));
    }
    // The upstream transport logs from its own spawned task. A dedicated
    // current-thread runtime keeps raw events from bound discovery private.
    let (broker, audit, subscriber) = (Arc::clone(broker), audit.cloned(), Dispatch::default());
    tokio::task::spawn_blocking(move || {
        Box::new(discover_with_transport_logs(
            &broker,
            audit.as_deref(),
            request,
            subscriber,
        ))
    })
    .await
    .inspect_err(|error| tracing::warn!(%error, "startup forward discovery task failed"))
}

fn publish_startup_discovery(
    registry: &RuntimeRegistry,
    request: ForwardDiscoveryRequest,
    result: Result<DiscoveredForward, DiscoveryFailure>,
) {
    if validate_refresh(registry, request.target()).is_ok() {
        let _ = publish_discovery(registry, request, result.map_err(|failure| failure.message));
    }
}

pub(crate) fn publish_discovery(
    registry: &RuntimeRegistry,
    request: ForwardDiscoveryRequest,
    result: Result<DiscoveredForward, String>,
) -> Result<PublishedForwardUpdate, ForwardPublicationError> {
    let published = registry.publish_forward_discovery(request, result);
    match &published {
        Ok(update) => log_status(&update.forward, false, false),
        Err(ForwardPublicationError::ReplacementFailed(message)) => {
            tracing::warn!(target: PUBLICATION_TARGET, %message, "forward replacement discovery failed");
        }
        _ => {}
    }
    published
}

fn discover_with_transport_logs(
    broker: &CredentialBroker,
    audit: Option<&dyn CredentialAuditSink>,
    request: ForwardDiscoveryRequest,
    subscriber: Dispatch,
) -> ProbeResult {
    let failed = Arc::new(AtomicBool::new(false));
    let dispatch = Dispatch::new(TransportLogs {
        parent: subscriber,
        failed: Arc::clone(&failed),
    });
    let result = tracing::dispatcher::with_default(&dispatch, || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| DiscoveryFailure {
                message: "cannot create forward discovery runtime".to_owned(),
                denied: false,
            })?;
        runtime.block_on(discover(broker, audit, &request))
    });
    (request, result, failed.load(Ordering::Relaxed))
}

fn next_schedule(denied: bool, previous: Option<&Retry>) -> Schedule {
    if denied {
        return Schedule::Paused;
    }
    let multiplier = match previous.map(|retry| &retry.schedule) {
        Some(Schedule::Backoff { multiplier, .. }) => (multiplier * 2).min(MAX_RETRY_MULTIPLIER),
        _ => 2,
    };
    Schedule::Backoff {
        finished: Instant::now(),
        multiplier,
    }
}

fn log_status(forward: &ForwardEntry, repeated: bool, transport_failed: bool) {
    let Some(message) = &forward.status_message else {
        return;
    };
    let name = &forward.name;
    if repeated && !forward.available {
        tracing::debug!(target: PUBLICATION_TARGET, forward = %name, %message, "published forward with status message");
    } else {
        tracing::warn!(target: PUBLICATION_TARGET, forward = %name, %message, "published forward with status message");
    }
    if transport_failed && !forward.available {
        log_transport(name, message, repeated);
    }
}

fn log_transport(name: &str, message: &str, repeated: bool) {
    if repeated {
        tracing::debug!(target: TRANSPORT_TARGET, forward = %name, %message, "forward discovery transport failed");
    } else {
        tracing::warn!(target: TRANSPORT_TARGET, forward = %name, %message, "forward discovery transport failed");
    }
}

struct TransportLogs {
    parent: Dispatch,
    failed: Arc<AtomicBool>,
}

fn is_transport_error(metadata: &Metadata<'_>) -> bool {
    metadata.is_event()
        && metadata.target() == TRANSPORT_TARGET
        && *metadata.level() == tracing::Level::ERROR
}

// The status publisher logs discovery credential failures with retry-aware severity. The
// underlying credential audit runs independently of tracing.
fn suppress_discovery_event(metadata: &Metadata<'_>) -> bool {
    if !metadata.is_event() {
        return false;
    }
    let fields = metadata.fields();
    match metadata.target() {
        "wanaku_infra::mcp_client" => {
            fields.field("server_name").is_some() && fields.field("version").is_some()
        }
        "wanaku_infra::credentials::discovery" => *metadata.level() == tracing::Level::WARN,
        _ => false,
    }
}

impl Subscriber for TransportLogs {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        is_transport_error(metadata)
            || (!suppress_discovery_event(metadata) && self.parent.enabled(metadata))
    }

    fn register_callsite(
        &self,
        metadata: &'static Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if is_transport_error(metadata) {
            tracing::subscriber::Interest::always()
        } else if suppress_discovery_event(metadata) {
            tracing::subscriber::Interest::never()
        } else {
            self.parent.register_callsite(metadata)
        }
    }

    fn event(&self, event: &Event<'_>) {
        if is_transport_error(event.metadata()) {
            self.failed.store(true, Ordering::Relaxed);
        } else if !suppress_discovery_event(event.metadata()) {
            self.parent.event(event);
        }
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        self.parent.new_span(attrs)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.parent.record(span, values);
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.parent.record_follows_from(span, follows);
    }

    fn enter(&self, span: &Id) {
        self.parent.enter(span);
    }

    fn exit(&self, span: &Id) {
        self.parent.exit(span);
    }

    fn clone_span(&self, span: &Id) -> Id {
        self.parent.clone_span(span)
    }

    fn try_close(&self, span: Id) -> bool {
        self.parent.try_close(span)
    }
}

#[async_trait::async_trait]
impl BackgroundService for Reconnect {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut retries = HashMap::new();
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => Box::pin(self.refresh_unavailable(&mut retries)).await,
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod progressive;
    use anyhow::{Context, Result};
    use wanaku_infra::credentials::CredentialAuditRecord;
    use wanaku_types::credentials::ResolverRegistry;

    use super::{
        BindingRegistry, CredentialAuditSink, CredentialBinding, CredentialBroker, Duration,
        ForwardEntry, ForwardRegistry, HashMap, Instant, Lifecycle, Reconnect, RegistrySnapshot,
        Retry, RuntimeRegistry, Schedule, auth_failure, next_schedule, referenced_bindings,
        should_discover_at_startup,
    };

    struct AuditSink;

    impl CredentialAuditSink for AuditSink {
        fn record_credential_audit(&self, _record: &CredentialAuditRecord) {}
    }

    fn forward(status: &str) -> ForwardEntry {
        ForwardEntry {
            name: "remote".to_owned(),
            address: "http://127.0.0.1:1/mcp".to_owned(),
            namespace: None,
            labels: HashMap::new(),
            server_info: None,
            available: false,
            is_static: false,
            status_message: Some(status.to_owned()),
            credential_bindings: HashMap::new(),
        }
    }

    fn reconnect(registry: &RuntimeRegistry) -> Reconnect {
        Reconnect {
            lifecycle: Lifecycle::new(registry.clone()),
            broker: std::sync::Arc::new(CredentialBroker::new(ResolverRegistry::new())),
            audit_sink: std::sync::Arc::new(AuditSink),
            interval: Duration::from_secs(1),
        }
    }

    #[tokio::test]
    async fn existing_auth_failure_pauses_until_forward_changes() {
        let registry = RuntimeRegistry::new();
        let mut entry = forward(
            "MCP server at [redacted] requires authentication (HTTP 401). Add a credential binding for discovery to this forward in wanaku.yaml",
        );
        registry.register_forward(entry.clone());
        let reconnect = reconnect(&registry);
        let mut retries = HashMap::new();
        for _ in 0..2 {
            reconnect.refresh_unavailable(&mut retries).await;
            assert!(matches!(retries[&entry.name].schedule, Schedule::Paused));
            assert!(
                registry
                    .get_forward(&entry.name)
                    .is_some_and(|current| auth_failure(&current))
            );
        }
        entry.credential_bindings.insert(
            wanaku_types::credentials::CredentialPurpose::Discovery,
            "missing".to_owned(),
        );
        registry.register_forward(entry.clone());
        reconnect.refresh_unavailable(&mut retries).await;
        assert!(matches!(
            retries[&entry.name].schedule,
            Schedule::Backoff { .. }
        ));
        registry.remove_forward(&entry.name);
        reconnect.refresh_unavailable(&mut retries).await;
        assert!(retries.is_empty());
    }

    fn binding() -> Result<CredentialBinding> {
        Ok(serde_json::from_value(serde_json::json!({
            "id": "credential",
            "forwardId": "remote",
            "origin": "https://example.test",
            "mechanism": {"type": "bearer"},
            "secretRefs": ["env:TEST_TOKEN"],
            "allowedPurposes": ["invocation"]
        }))?)
    }

    #[tokio::test]
    async fn adopts_legacy_redacted_denial_without_a_probe() -> Result<()> {
        let registry = RuntimeRegistry::new();
        let denial =
            "MCP server at [redacted] rejected the credential: insufficient <redacted> (HTTP 403)";
        let mut entry = forward(denial);
        let binding = binding()?;
        entry.credential_bindings.insert(
            wanaku_types::credentials::CredentialPurpose::Discovery,
            binding.id.clone(),
        );
        registry.register_binding(binding);
        registry.register_forward(entry.clone());
        let mut retries = HashMap::new();
        reconnect(&registry).refresh_unavailable(&mut retries).await;
        assert!(matches!(retries[&entry.name].schedule, Schedule::Paused));
        assert_eq!(
            registry
                .get_forward(&entry.name)
                .and_then(|stored| stored.status_message)
                .as_deref(),
            Some(denial)
        );
        for message in ["<redacted>", "<redacted> [redacted]<redacted>"] {
            entry.status_message = Some(message.to_owned());
            assert!(!auth_failure(&entry));
        }
        Ok(())
    }

    #[test]
    fn binding_changes_invalidate_a_paused_retry() -> Result<()> {
        let registry = RuntimeRegistry::new();
        let mut entry = forward(
            "MCP server at [redacted] rejected the credential: insufficient <redacted> (HTTP 403)",
        );
        let binding = binding()?;
        entry.credential_bindings.insert(
            wanaku_types::credentials::CredentialPurpose::Discovery,
            binding.id.clone(),
        );
        let paused = Retry {
            bindings: referenced_bindings(&registry, &entry),
            schedule: next_schedule(true, None),
            forward: entry.clone(),
        };
        assert!(!paused.ready(Instant::now(), Duration::from_secs(1)));
        registry.register_binding(binding);
        assert!(!paused.matches(&entry, &referenced_bindings(&registry, &entry)));
        Ok(())
    }

    #[tokio::test]
    async fn transient_refresh_releases_a_pause() -> Result<()> {
        let registry = RuntimeRegistry::new();
        let mut entry = forward("MCP server at [redacted] requires authentication (HTTP 401)");
        entry.credential_bindings.insert(
            wanaku_types::credentials::CredentialPurpose::Discovery,
            "missing".to_owned(),
        );
        registry.register_forward(entry.clone());
        let reconnect = reconnect(&registry);
        let paused = reconnect
            .refresh(&entry.name, None)
            .await
            .context("missing pause")?;
        assert!(matches!(paused.schedule, Schedule::Paused));
        registry.update_forward_if(
            &entry.name,
            |_| true,
            |stored| {
                stored.status_message = Some("manual refresh failed transiently".to_owned());
            },
        );
        let retry = reconnect
            .refresh(&entry.name, Some(paused))
            .await
            .context("missing retry")?;
        assert!(matches!(
            retry.schedule,
            Schedule::Backoff { multiplier: 2, .. }
        ));
        Ok(())
    }

    #[test]
    fn startup_discovery_preserves_denials_until_a_binding_changes() -> Result<()> {
        use wanaku_types::credentials::SecretRef;

        let registry = RuntimeRegistry::new();
        let mut entry = forward("MCP server at [redacted] requires authentication (HTTP 401)");
        let mut binding = binding()?;
        entry.credential_bindings.insert(
            wanaku_types::credentials::CredentialPurpose::Invocation,
            binding.id.clone(),
        );
        let mut snapshot = RegistrySnapshot::default();
        assert!(!should_discover_at_startup(&registry, &snapshot, &entry));
        registry.register_binding(binding.clone());
        assert!(should_discover_at_startup(&registry, &snapshot, &entry));

        let active = registry
            .get_binding(&binding.id)
            .context("active binding")?;
        assert_ne!(active.cache_generation, binding.cache_generation);
        snapshot.bindings.push(binding.clone());
        assert!(!should_discover_at_startup(&registry, &snapshot, &entry));

        binding.secret_refs = vec![SecretRef::parse("env:ROTATED_TEST_SECRET")?];
        registry.register_binding(binding);
        assert!(should_discover_at_startup(&registry, &snapshot, &entry));

        entry.is_static = true;
        assert!(should_discover_at_startup(
            &RuntimeRegistry::new(),
            &RegistrySnapshot::default(),
            &entry
        ));
        Ok(())
    }

    #[test]
    fn transient_backoff_doubles_and_caps() -> Result<()> {
        let entry = forward("failed to connect: unexpected HTTP 401 in upstream error detail");
        let interval = Duration::from_secs(30);
        let mut retry = Retry {
            schedule: next_schedule(false, None),
            forward: entry,
            bindings: HashMap::new(),
        };
        for multiplier in [2, 4, 8, 16, 32, 32] {
            let finished = match retry.schedule {
                Schedule::Backoff { finished, .. } => Some(finished),
                Schedule::Paused => None,
            };
            let finished = finished.context("transient failures must remain eligible for retry")?;
            let deadline = finished + interval * multiplier;
            assert!(!retry.ready(deadline - Duration::from_millis(1), interval));
            assert!(retry.ready(deadline, interval));
            retry.schedule = next_schedule(false, Some(&retry));
        }
        Ok(())
    }

    #[tokio::test]
    async fn alternating_transient_status_keeps_exponential_backoff() -> Result<()> {
        let registry = RuntimeRegistry::new();
        let mut entry = forward("first");
        let name = entry.name.clone();
        entry.credential_bindings.insert(
            wanaku_types::credentials::CredentialPurpose::Discovery,
            "missing".to_owned(),
        );
        registry.register_forward(entry);
        let reconnect = reconnect(&registry);
        let mut retry = None;
        for (message, expected) in [("first", 2), ("second", 4), ("first", 8)] {
            registry.update_forward_if(
                &name,
                |_| true,
                |entry| {
                    entry.status_message = Some(message.to_owned());
                },
            );
            let mut current = reconnect
                .refresh(&name, retry)
                .await
                .context("retry missing")?;
            assert_eq!(make_retry_due(&mut current, reconnect.interval)?, expected);
            retry = Some(current);
        }
        Ok(())
    }

    fn make_retry_due(retry: &mut Retry, interval: Duration) -> Result<u32> {
        match &mut retry.schedule {
            Schedule::Backoff {
                finished,
                multiplier,
            } => {
                *finished -= interval * *multiplier;
                Ok(*multiplier)
            }
            Schedule::Paused => anyhow::bail!("transient failure paused discovery"),
        }
    }
}
