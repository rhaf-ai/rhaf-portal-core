use std::time::Duration;

use rhaf_api::models::{Forward, ForwardRequest};
use wanaku_infra::credentials::{CredentialAuditSink, CredentialBroker};
use wanaku_infra::registry::{
    DiscoveredForward, ForwardDiscoveryRequest, ForwardPublicationError, RuntimeRegistry,
};
use wanaku_types::credentials::{CredentialPurpose, binding::NormalizedOrigin};
use wanaku_types::persistence::PersistenceError;
use wanaku_types::registry::{ForwardEntry, ForwardRegistry, validate_namespace_name};

use super::{
    INTENT, Lifecycle, LifecycleError, REGISTERING, Registration, Reservations, STATE, label,
    validate_discovery,
};
use crate::reconnect::discovery::discover;
use crate::reconnect::publish_discovery;

const PERSISTENCE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    Create,
    Replace,
}

pub enum WriteOutcome {
    Created,
    Replaced,
    CleanupPending,
}

impl Lifecycle {
    pub async fn list(&self) -> Result<Vec<Forward>, LifecycleError> {
        let guard = self.commit_guard().await;
        Registration::views(self.registry(), &guard)
    }

    pub async fn read(&self, name: &str) -> Result<Forward, WriteError> {
        let guard = self.commit_guard().await;
        if let Some(deletion) = guard.deletions.get(name) {
            return Ok(deletion.view.clone());
        }
        let registration =
            Registration::lookup(self.registry(), name)?.ok_or(WriteError::Missing)?;
        Ok(registration.view(self.registry())?)
    }

    pub async fn write(
        &self,
        request: ForwardRequest,
        mode: WriteMode,
        broker: &CredentialBroker,
        audit_sink: Option<&dyn CredentialAuditSink>,
    ) -> Result<(WriteOutcome, Forward), WriteError> {
        validate_request(&request).map_err(WriteError::InvalidRequest)?;
        let (registration, discovery) = Box::pin(self.begin_write(request, mode)).await?;
        let result = Box::pin(prepare(broker, audit_sink, &discovery)).await;

        Box::pin(self.finish_write(registration, discovery, result, mode)).await
    }

    async fn finish_write(
        &self,
        registration: Registration,
        discovery: ForwardDiscoveryRequest,
        result: Box<Result<DiscoveredForward, String>>,
        mode: WriteMode,
    ) -> Result<(WriteOutcome, Forward), WriteError> {
        // Keep publication and the response view together while waiting for the registry flush.
        let mut commit = self.commit_guard().await;
        let registry = self.registry();
        if commit.deletions.contains_key(&registration.forward) {
            return Err(LifecycleError::Conflict.into());
        }
        let outcome = Box::pin(self.publish(&registration, discovery, *result, mode)).await;
        if outcome.is_err()
            && mode == WriteMode::Create
            && registry.get_forward(&registration.forward).is_none()
        {
            commit
                .unconfirmed_creates
                .insert(registration.id().to_owned());
        }
        let outcome = outcome?;
        wait_for_persistence(registry.clone()).await?;
        Ok((outcome, registration.view(registry)?))
    }

    async fn begin_write(
        &self,
        request: ForwardRequest,
        mode: WriteMode,
    ) -> Result<(Registration, ForwardDiscoveryRequest), WriteError> {
        let (base, candidate) = discovery_target(request);
        if mode == WriteMode::Replace {
            let guard = self.commit_guard().await;
            if guard.deletions.contains_key(&candidate.name) {
                return Err(LifecycleError::Conflict.into());
            }
            return begin_replacement(self.registry(), &base, candidate);
        }
        let mut guard = self.commit_guard().await;
        let registration = self.reserve_create(&base, &candidate, &guard)?;
        guard
            .unconfirmed_creates
            .insert(registration.id().to_owned());
        wait_for_persistence(self.registry().clone()).await?;
        guard.unconfirmed_creates.remove(registration.id());
        let discovery = begin_discovery(self.registry(), &registration, candidate, false)?;
        Ok((registration, discovery))
    }

    fn reserve_create(
        &self,
        base: &str,
        candidate: &ForwardEntry,
        guard: &Reservations,
    ) -> Result<Registration, WriteError> {
        let registry = self.registry();
        let name = &candidate.name;
        let Some(registration) = Registration::lookup(registry, name)? else {
            let intent = serde_json::to_string(candidate).map_err(|_| WriteError::Persistence)?;
            return Ok(self.reserve_with_intent(name, base, Some(intent), guard)?);
        };
        if guard.deletions.contains_key(name)
            || !guard.unconfirmed_creates.contains(registration.id())
            || registration.base() != base
            || registry.get_forward(name).is_some()
        {
            return Err(LifecycleError::Conflict.into());
        }
        let marker =
            registration.owned_namespace(registry, &registration.conventional_namespace())?;
        let intent = label(&marker.labels, INTENT)
            .and_then(|value| serde_json::from_str::<ForwardEntry>(value).ok());
        if label(&marker.labels, STATE) != Some(REGISTERING)
            || !intent.is_some_and(|saved| {
                saved.address == candidate.address
                    && saved.labels == candidate.labels
                    && saved.credential_bindings == candidate.credential_bindings
            })
        {
            return Err(LifecycleError::Conflict.into());
        }
        // A failed generation needs a fresh snapshot before it can be flushed again.
        registry
            .try_register_namespace(marker)
            .map_err(LifecycleError::Registry)?;
        Ok(registration)
    }
}

async fn prepare(
    broker: &CredentialBroker,
    audit_sink: Option<&dyn CredentialAuditSink>,
    discovery: &ForwardDiscoveryRequest,
) -> Box<Result<DiscoveredForward, String>> {
    Box::new(
        discover(broker, audit_sink, discovery)
            .await
            .map_err(|failure| failure.message),
    )
}

impl Lifecycle {
    pub(super) async fn publish(
        &self,
        registration: &Registration,
        request: ForwardDiscoveryRequest,
        result: Result<DiscoveredForward, String>,
        mode: WriteMode,
    ) -> Result<WriteOutcome, WriteError> {
        let registry = self.registry();
        validate_discovery(registry, request.target())?;
        if mode == WriteMode::Create {
            self.attach_progressive(registration, REGISTERING).await?;
        } else if result.is_ok() {
            self.attach_progressive(registration, super::ACTIVE).await?;
        }
        match (mode, publish_discovery(registry, request, result)) {
            (WriteMode::Replace, Ok(_)) => Ok(WriteOutcome::Replaced),
            (WriteMode::Create, Ok(_)) => {
                registration.mark_active(registry)?;
                Ok(WriteOutcome::Created)
            }
            (WriteMode::Create, Err(ForwardPublicationError::Stale(_))) => {
                registration.mark_failed(registry)?;
                if let Some(host) = &self.progressive {
                    Box::pin(host.detach(registration)).await?;
                }
                Ok(WriteOutcome::CleanupPending)
            }
            (_, Err(error)) => Err(error.into()),
        }
    }
}

fn discovery_target(request: ForwardRequest) -> (String, ForwardEntry) {
    let candidate = ForwardEntry {
        name: request.name,
        address: request.address,
        namespace: None,
        server_info: None,
        labels: request.labels.into_iter().collect(),
        available: false,
        is_static: false,
        status_message: None,
        credential_bindings: [
            (
                CredentialPurpose::Discovery,
                request.credential_bindings.discovery,
            ),
            (
                CredentialPurpose::Invocation,
                request.credential_bindings.invocation,
            ),
        ]
        .into_iter()
        .filter_map(|(purpose, binding)| binding.map(|id| (purpose, id)))
        .collect(),
    };
    (request.namespace_base, candidate)
}

fn begin_replacement(
    registry: &RuntimeRegistry,
    base: &str,
    candidate: ForwardEntry,
) -> Result<(Registration, ForwardDiscoveryRequest), WriteError> {
    let registration =
        Registration::lookup(registry, &candidate.name)?.ok_or(WriteError::Missing)?;
    if registration.base() != base || registry.get_forward(&candidate.name).is_none() {
        return Err(LifecycleError::Conflict.into());
    }
    let discovery = begin_discovery(registry, &registration, candidate, true)?;
    Ok((registration, discovery))
}

pub(super) fn begin_discovery(
    registry: &RuntimeRegistry,
    registration: &Registration,
    mut candidate: ForwardEntry,
    replace: bool,
) -> Result<ForwardDiscoveryRequest, WriteError> {
    registration.apply_to_forward(&mut candidate)?;
    validate_discovery(registry, &candidate)?;
    Ok(registry.begin_forward_registration(candidate, replace)?)
}

fn validate_request(request: &ForwardRequest) -> Result<(), &'static str> {
    if request.name.is_empty() {
        return Err("forward name is invalid or does not match the path");
    }
    if request.namespace_base.len() > 51
        || validate_namespace_name(&request.namespace_base).is_err()
    {
        return Err("namespaceBase is invalid");
    }
    if !valid_address(&request.address) {
        return Err("address must be an absolute HTTP(S) URL without credentials");
    }
    if request
        .labels
        .keys()
        .any(|key| super::is_lifecycle_label(key))
    {
        return Err("labels contain a reserved lifecycle key");
    }
    let bindings = &request.credential_bindings;
    if [
        bindings.discovery.as_deref(),
        bindings.invocation.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|id| id.trim().is_empty())
    {
        return Err("credential binding identifiers must be nonempty");
    }
    Ok(())
}

pub(super) fn valid_address(address: &str) -> bool {
    let authority = address
        .split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next());
    authority.is_some_and(|authority| !authority.contains('@'))
        && NormalizedOrigin::from_address(address).is_ok()
}

pub async fn wait_for_persistence(registry: RuntimeRegistry) -> Result<(), WriteError> {
    match tokio::task::spawn_blocking(move || registry.flush_persistence(PERSISTENCE_TIMEOUT)).await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(PersistenceError::Coordination(message)))
            if message == "timed out waiting for registry persistence" =>
        {
            Err(WriteError::Timeout)
        }
        _ => Err(WriteError::Persistence),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("{0}")]
    InvalidRequest(&'static str),
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    #[error(transparent)]
    Publication(#[from] ForwardPublicationError),
    #[error("forward registration not found")]
    Missing,
    #[error("registry persistence failed")]
    Persistence,
    #[error("registry persistence timed out")]
    Timeout,
}
