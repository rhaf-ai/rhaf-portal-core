use std::collections::hash_map::Entry;

use rhaf_api::models::{Forward, LifecycleState};
use wanaku_infra::credentials::CredentialBroker;
use wanaku_infra::registry::{ConditionalRemoval, RuntimeRegistry};
use wanaku_types::registry::{ForwardRegistry, NamespaceEntry, NamespaceRegistry};

use super::write::wait_for_persistence;
use super::{
    DELETING, Lifecycle, LifecycleError, Registration, STATE, WriteError, namespace_has_contents,
};

pub(super) struct PendingDeletion {
    pub view: Forward,
    running: bool,
    removed_namespace: Option<NamespaceEntry>,
}

impl Lifecycle {
    pub async fn delete(
        &self,
        name: &str,
        broker: &CredentialBroker,
    ) -> Result<Forward, WriteError> {
        let mut view = {
            let mut guard = self.commit_guard().await;
            let deletion = match guard.deletions.entry(name.to_owned()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(PendingDeletion::new(self.registry(), name)?),
            };
            if std::mem::replace(&mut deletion.running, true) {
                return Ok(deletion.view.clone());
            }
            deletion.view.clone()
        };
        let result = self.finish_deletion(name, broker).await;
        let mut guard = self.commit_guard().await;
        if matches!(result, Ok(true)) {
            guard.deletions.remove(name);
            guard.unconfirmed_creates.remove(&view.registration_id);
            view.state = LifecycleState::Deleted;
            view.available = None;
            view.message = None;
        } else if let Some(deletion) = guard.deletions.get_mut(name) {
            deletion.running = false;
        }
        result.map(|_| view)
    }

    async fn finish_deletion(
        &self,
        name: &str,
        broker: &CredentialBroker,
    ) -> Result<bool, WriteError> {
        let registry = self.registry();
        let registration = {
            let mut guard = self.commit_guard().await;
            let deletion = guard
                .deletions
                .get_mut(name)
                .ok_or(LifecycleError::Conflict)?;
            deletion.queue_marker_or_retry(registry)?
        };
        let complete = if let Some(registration) = registration {
            wait_for_persistence(registry.clone()).await?;
            let mut guard = self.commit_guard().await;
            let deletion = guard
                .deletions
                .get_mut(name)
                .ok_or(LifecycleError::Conflict)?;
            if let Some(host) = &self.progressive {
                Box::pin(host.detach(&registration)).await?;
            }
            deletion.removed_namespace = registration.clean_up(registry, broker)?;
            deletion.removed_namespace.is_some()
        } else {
            true
        };
        wait_for_persistence(registry.clone()).await?;
        Ok(complete)
    }
}

impl PendingDeletion {
    fn new(registry: &RuntimeRegistry, name: &str) -> Result<Self, WriteError> {
        let registration = Registration::lookup(registry, name)?.ok_or_else(|| {
            if registry.get_forward(name).is_some() {
                WriteError::from(LifecycleError::Conflict)
            } else {
                WriteError::Missing
            }
        })?;
        registration.check_progressive_ownership(registry)?;
        let mut view = registration.view(registry)?;
        view.state = LifecycleState::Deleting;
        Ok(Self {
            view,
            running: false,
            removed_namespace: None,
        })
    }

    fn queue_marker_or_retry(
        &mut self,
        registry: &RuntimeRegistry,
    ) -> Result<Option<Registration>, LifecycleError> {
        if let Some(namespace) = &self.removed_namespace {
            if registry.persistence_status().last_error.is_none() {
                return Ok(None);
            }
            // A failed save needs a new snapshot. Restore the owned marker
            // under the reservation, then redo the normal deletion barriers.
            if registry.get_namespace(&namespace.name).is_some()
                || namespace_has_contents(registry, &namespace.name)
            {
                return Err(LifecycleError::Conflict);
            }
            registry
                .try_register_namespace(namespace.clone())
                .map_err(LifecycleError::Registry)?;
            self.removed_namespace = None;
        }
        let registration = Registration::lookup(registry, &self.view.name)?
            .filter(|registration| {
                registration.id == self.view.registration_id
                    && registration.base == self.view.namespace_base
            })
            .ok_or(LifecycleError::Conflict)?;
        registration.check_progressive_ownership(registry)?;
        let mut namespace =
            registration.owned_namespace(registry, &registration.conventional_namespace())?;
        namespace
            .labels
            .insert(STATE.to_owned(), DELETING.to_owned());
        registry
            .try_register_namespace(namespace)
            .map_err(LifecycleError::Registry)?;
        Ok(Some(registration))
    }
}

impl Registration {
    fn check_progressive_ownership(
        &self,
        registry: &RuntimeRegistry,
    ) -> Result<(), LifecycleError> {
        let name = self.progressive_namespace();
        if registry.get_namespace(&name).is_some() {
            self.owned_namespace(registry, &name)?;
        }
        Ok(())
    }

    fn clean_up(
        &self,
        registry: &RuntimeRegistry,
        broker: &CredentialBroker,
    ) -> Result<Option<NamespaceEntry>, LifecycleError> {
        if Self::lookup(registry, &self.forward)?.as_ref() != Some(self) {
            return Err(LifecycleError::Conflict);
        }
        let conventional = self.owned_namespace(registry, &self.conventional_namespace())?;
        if super::label(&conventional.labels, STATE) != Some(DELETING) {
            return Err(LifecycleError::Conflict);
        }
        let progressive = self.progressive_namespace();
        self.check_progressive_ownership(registry)?;
        // Wanaku removes the discovered tools, resources and prompts owned by
        // the forward in the same conditional operation.
        let removed = registry.remove_forward_if(&self.forward, |forward| {
            self.labels_match(&forward.labels)
                && forward.namespace.as_deref() == Some(conventional.name.as_str())
        });
        match removed {
            ConditionalRemoval::Removed(forward) => {
                broker.cache().invalidate_forward(forward.forward_id());
            }
            ConditionalRemoval::PreconditionFailed => return Err(LifecycleError::Conflict),
            ConditionalRemoval::NotFound => {}
        }
        if !remove_empty_namespace(registry, &progressive)
            || !remove_empty_namespace(registry, &conventional.name)
        {
            return Ok(None);
        }
        Ok(Some(conventional))
    }
}

fn remove_empty_namespace(registry: &RuntimeRegistry, name: &str) -> bool {
    !namespace_has_contents(registry, name) && registry.try_remove_namespace(name).is_ok()
}
