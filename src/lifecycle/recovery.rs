use std::sync::Arc;

use wanaku_infra::credentials::{CredentialAuditSink, CredentialBroker};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::registry::{ForwardEntry, ForwardRegistry, NamespaceEntry, NamespaceRegistry};

use crate::reconnect::discover_at_startup;

use super::write::{begin_discovery, valid_address, wait_for_persistence};
use super::{
    ACTIVE, DELETING, FAILED, INTENT, Lifecycle, LifecycleError, REGISTERING, Registration, STATE,
    WriteError, WriteMode, label, namespace_has_contents, namespace_is_occupied, reservation_owner,
    restore_peer,
};

impl Lifecycle {
    /// Reconcile the loaded registry before listeners or reconnect can modify it.
    pub async fn recover(
        &self,
        broker: &Arc<CredentialBroker>,
        audit: Option<&Arc<dyn CredentialAuditSink>>,
    ) -> Result<(), WriteError> {
        let namespaces = self.registry().list_namespaces();
        for namespace in &namespaces {
            report(namespace, self.resume(namespace, broker, audit).await)?;
        }
        wait_for_persistence(self.registry().clone()).await
    }

    /// Keep ownership conflicts isolated and retry failed host activation before serving.
    pub async fn repair_presentation(&self) -> Result<(), WriteError> {
        let guard = self.commit_guard().await;
        let registry = self.registry();
        for namespace in registry.list_namespaces() {
            let Some(registration) = active_registration(registry, &namespace) else {
                continue;
            };
            if guard.deletion_pending(&registration.forward) {
                continue;
            }
            let mut result = Box::pin(self.restore_facade(&registration)).await;
            if result.is_err()
                && !matches!(result, Err(WriteError::Lifecycle(LifecycleError::Conflict)))
            {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                result = Box::pin(self.restore_facade(&registration)).await;
            }
            match result {
                Err(WriteError::Lifecycle(LifecycleError::Conflict)) => {
                    tracing::warn!(namespace = %namespace.name, "progressive namespace ownership conflict");
                }
                result => result?,
            }
        }
        Ok(())
    }

    async fn restore_facade(&self, registration: &Registration) -> Result<(), WriteError> {
        let registry = self.registry();
        let name = registration.progressive_namespace();
        let previous = registry.get_namespace(&name);
        registration.repair_peer(registry, ACTIVE)?;
        let changed = previous
            .as_ref()
            .and_then(|entry| label(&entry.labels, STATE))
            != Some(ACTIVE);
        if changed && let Err(error) = wait_for_persistence(registry.clone()).await {
            restore_peer(registry, &name, previous)?;
            return Err(error);
        }
        if let Some(host) = &self.progressive
            && let Err(error) = Box::pin(host.attach(registry, registration)).await
        {
            if changed {
                restore_peer(registry, &name, previous)?;
            }
            return Err(error.into());
        }
        Ok(())
    }

    async fn resume(
        &self,
        namespace: &NamespaceEntry,
        broker: &Arc<CredentialBroker>,
        audit: Option<&Arc<dyn CredentialAuditSink>>,
    ) -> Result<(), WriteError> {
        let Some(registration) = owned_registration(namespace) else {
            return Ok(());
        };
        if namespace.name == registration.progressive_namespace() {
            return if label(&namespace.labels, STATE) == Some(REGISTERING) {
                self.remove_orphan_peer(&registration)
            } else {
                Ok(())
            };
        }
        match label(&namespace.labels, STATE) {
            Some(DELETING | FAILED) => {
                self.delete(&registration.forward, broker).await?;
            }
            Some(REGISTERING) => {
                Box::pin(self.resume_registration(&registration, namespace, broker, audit)).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn resume_registration(
        &self,
        registration: &Registration,
        namespace: &NamespaceEntry,
        broker: &Arc<CredentialBroker>,
        audit: Option<&Arc<dyn CredentialAuditSink>>,
    ) -> Result<(), WriteError> {
        let registry = self.registry();
        if Registration::lookup(registry, &registration.forward)?.as_ref() != Some(registration) {
            return Err(LifecycleError::Conflict.into());
        }
        if registry.get_forward(&registration.forward).is_some() {
            registration.set_marker_state(registry, ACTIVE)?;
            return Ok(());
        }
        let Some(intent) = label(&namespace.labels, INTENT) else {
            self.delete(&registration.forward, broker).await?;
            return Ok(());
        };
        Box::pin(self.replay_intent(registration, intent, broker, audit)).await
    }

    async fn replay_intent(
        &self,
        registration: &Registration,
        intent: &str,
        broker: &Arc<CredentialBroker>,
        audit: Option<&Arc<dyn CredentialAuditSink>>,
    ) -> Result<(), WriteError> {
        let registry = self.registry();
        let candidate = parse_intent(intent, registration)?;
        registration.repair_peer(registry, REGISTERING)?;
        let discovery = begin_discovery(registry, registration, candidate, false)?;
        let probe = Box::pin(discover_at_startup(broker, audit, discovery))
            .await
            .map_err(|_| LifecycleError::Registry("startup discovery task failed".to_owned()))?;
        let (discovery, result, _) = *probe;
        let _commit = self.commit_guard().await;
        Box::pin(self.publish(
            registration,
            discovery,
            result.map_err(|failure| failure.message),
            WriteMode::Create,
        ))
        .await?;
        Ok(())
    }

    fn remove_orphan_peer(&self, registration: &Registration) -> Result<(), WriteError> {
        let registry = self.registry();
        if namespace_is_occupied(registry, &registration.conventional_namespace())
            || registry.get_forward(&registration.forward).is_some()
        {
            return Ok(());
        }
        let name = registration.progressive_namespace();
        if registry.get_namespace(&name).is_some() {
            registration.owned_namespace(registry, &name)?;
            if !namespace_has_contents(registry, &name) {
                registry
                    .try_remove_namespace(&name)
                    .map_err(LifecycleError::Registry)?;
            }
        }
        Ok(())
    }
}

impl Registration {
    pub(super) fn repair_peer(
        &self,
        registry: &RuntimeRegistry,
        state: &str,
    ) -> Result<(), LifecycleError> {
        let name = self.progressive_namespace();
        let mut peer = match registry.get_namespace(&name) {
            Some(_) => self.owned_namespace(registry, &name)?,
            None if namespace_has_contents(registry, &name) => {
                return Err(LifecycleError::Conflict);
            }
            None => {
                return registry
                    .try_register_namespace(self.namespace(name, state))
                    .map_err(LifecycleError::Registry);
            }
        };
        if label(&peer.labels, STATE) == Some(state) {
            return Ok(());
        }
        peer.labels.insert(STATE.to_owned(), state.to_owned());
        registry
            .try_register_namespace(peer)
            .map_err(LifecycleError::Registry)
    }
}

fn active_registration(
    registry: &RuntimeRegistry,
    namespace: &NamespaceEntry,
) -> Option<Registration> {
    let registration = owned_registration(namespace)?;
    (namespace.name == registration.conventional_namespace()
        && label(&namespace.labels, STATE) == Some(ACTIVE)
        && Registration::lookup(registry, &registration.forward)
            .ok()?
            .as_ref()
            == Some(&registration)
        && registry.get_forward(&registration.forward).is_some())
    .then_some(registration)
}

fn owned_registration(namespace: &NamespaceEntry) -> Option<Registration> {
    let registration = Registration::from_labels(reservation_owner(namespace)?, &namespace.labels)?;
    (!namespace.is_virtual()
        && (namespace.name == registration.conventional_namespace()
            || namespace.name == registration.progressive_namespace()))
    .then_some(registration)
}

fn parse_intent(intent: &str, registration: &Registration) -> Result<ForwardEntry, LifecycleError> {
    let candidate: ForwardEntry =
        serde_json::from_str(intent).map_err(|_| LifecycleError::Conflict)?;
    if candidate.name != registration.forward
        || candidate.namespace.is_some()
        || candidate.is_static
        || !valid_address(&candidate.address)
        || candidate
            .labels
            .keys()
            .any(|key| super::is_lifecycle_label(key))
        || candidate
            .credential_bindings
            .values()
            .any(|id| id.trim().is_empty())
    {
        return Err(LifecycleError::Conflict);
    }
    Ok(candidate)
}

fn report(namespace: &NamespaceEntry, result: Result<(), WriteError>) -> Result<(), WriteError> {
    match result {
        Err(
            error @ (WriteError::Persistence
            | WriteError::Timeout
            | WriteError::Lifecycle(LifecycleError::Attachment)),
        ) => Err(error),
        Err(error) => {
            tracing::warn!(namespace = %namespace.name, %error, "lifecycle recovery could not reconcile a registration");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}
