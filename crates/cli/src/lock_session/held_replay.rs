use serde::Deserialize;
use sift_backend::{
    EntityPath, ReplayOutcome, ReplayPatch, ReplayPlan, ReplayReport, ReplayScope, ReplayTarget,
    RouteConnection,
};
use sift_core::config::NamespaceProfile;
use sift_core::write_confirmation::{ApplyError, authorize_apply};
use uuid::Uuid;

use super::demo::DemoOwner;
use super::{Approval, Owner, now};
use crate::args::ReplayModeArg;
use crate::driver::{self, Deadline, WriteWait};
use crate::output::{ErrorKind, Failure, Outcome};
use crate::{profile, writes};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HeldReplay {
    handles: Vec<Uuid>,
    mode: ReplayModeArg,
    destination: Destination,
    destination_profile: Option<String>,
    #[serde(default)]
    patch: ReplayPatch,
    #[serde(default)]
    approval: Approval,
    confirm_destination: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Destination {
    Queue(String),
    Topic(String),
}

impl HeldReplay {
    fn target(&self) -> Result<EntityPath, Failure> {
        let target = match &self.destination {
            Destination::Queue(name) => EntityPath::Queue(name.clone()),
            Destination::Topic(name) => EntityPath::Topic(name.clone()),
        };
        if !ReplayTarget::valid_entity(&target) {
            return Err(Failure::invalid_target());
        }
        self.patch.validate().map_err(|_| {
            Failure::new(ErrorKind::InvalidInput, "The replay overrides are invalid.")
        })?;
        Ok(target)
    }

    pub(super) fn run_simulated(self, owner: &mut DemoOwner) -> Result<Outcome, Failure> {
        if owner.source.replay_destination().is_none() || self.destination_profile.is_some() {
            return Err(Failure::invalid_target());
        }
        let target = self.target()?;
        owner.replay(
            &self.handles,
            &target,
            self.mode.mode(),
            &self.patch,
            &self.approval,
        )
    }

    pub(super) fn run(self, owner: &mut Owner, deadline: &Deadline) -> Result<Outcome, Failure> {
        owner.ensure_active()?;
        if owner.source.replay_destination().is_none() {
            return Err(Failure::invalid_target());
        }
        driver::require_namespace_write(owner.connection.scope.as_ref())?;
        let target = self.target()?;
        let mode = self.mode.mode();
        let destination = match self.destination_profile.as_deref() {
            Some(selector) => profile::select(&owner.config, selector)?.clone(),
            None => owner.profile.clone(),
        };
        let selected = owner.select(&self.handles, now())?;
        if !self.approval.apply {
            return Ok(writes::replay_preview(
                &owner.profile,
                &owner.source,
                &destination,
                &target,
                mode,
                selected.len(),
                &self.patch,
            ));
        }
        let origin = owner.connection.route();
        // An explicit destination must still match the saved approval snapshot,
        // even when publication will reuse the owning connection.
        let (destination, secret) = if self.destination_profile.is_none() {
            (destination, None)
        } else {
            let (profile, secret, _, scope) =
                driver::load_lock_profile(destination.id.to_string(), Some(destination), deadline)?;
            driver::require_namespace_write(scope.as_ref())?;
            let peer_secret = (profile.id != origin.ns).then_some(secret);
            (profile, peer_secret)
        };
        authorize_route(
            owner,
            &destination,
            &target,
            &self.approval,
            self.confirm_destination.as_deref(),
        )?;
        let peer = connect_destination(owner, origin, destination, secret, deadline)?;
        // Connection setup can take long enough for a selected lock to expire.
        let progress = sift_backend::ReplayProgress::default();
        let mut receiver_lost = false;
        let result = owner.select(&self.handles, now()).map(|selected| {
            owner.connection.replay(
                deadline,
                &owner.source,
                ReplayPlan {
                    source_connection: origin,
                    target: ReplayTarget {
                        connection: peer,
                        entity: target.clone(),
                    },
                    scope: ReplayScope::Selected(selected),
                    mode,
                    patch: self.patch,
                },
                progress.clone(),
                || receiver_lost = true,
            )
        });
        if peer != origin {
            owner.connection.disconnect_peer(peer.ns);
        }
        let result = result?;
        if receiver_lost {
            owner.stop();
        } else if let Ok(Ok(report)) = &result {
            if writes::matches_replay(report, &owner.source, &target, &selected) {
                reconcile_handles(owner, &self.handles, report);
            } else {
                owner.stop();
            }
        } else if matches!(&result, Err(WriteWait::Submitted(_))) {
            owner.stop();
        }
        Ok(writes::complete_replay(
            result,
            &owner.source,
            &target,
            &selected,
            mode,
            &progress,
        ))
    }
}

fn authorize_route(
    owner: &Owner,
    destination: &NamespaceProfile,
    target: &EntityPath,
    approval: &Approval,
    confirm_destination: Option<&str>,
) -> Result<(), Failure> {
    authorize_apply(
        approval.apply,
        Some(writes::confirmation(
            &owner.profile,
            &owner.source.entity,
            approval.confirm_source.as_deref(),
        )),
        Some(writes::confirmation(
            destination,
            target,
            confirm_destination,
        )),
    )
    .map_err(|error| {
        if error == ApplyError::ConfirmDestination {
            Failure::new(
                ErrorKind::Authorization,
                "Confirm the resolved Production destination for this operation.",
            )
        } else {
            super::approval_failure(error)
        }
    })
}

fn connect_destination(
    owner: &Owner,
    origin: RouteConnection,
    destination: NamespaceProfile,
    secret: Option<sift_core::secrets::SecretString>,
    deadline: &Deadline,
) -> Result<RouteConnection, Failure> {
    let Some(secret) = secret else {
        return Ok(origin);
    };
    let ns = destination.id;
    let result = owner.connection.connect_peer(deadline, destination, secret);
    if result.is_err() {
        owner.connection.disconnect_peer(ns);
    }
    result
}

fn reconcile_handles(owner: &mut Owner, handles: &[Uuid], report: &ReplayReport) {
    if report.entries.iter().any(|entry| {
        matches!(
            entry.outcome,
            ReplayOutcome::PublishedNotCompleted {
                source_receiver_lost: true,
                ..
            }
        )
    }) {
        owner.stop();
        return;
    }
    // Keep the original only when the receipt says it remains usable.
    let now = now();
    for (id, entry) in handles.iter().zip(&report.entries) {
        if !matches!(
            entry.outcome,
            ReplayOutcome::Copied { .. }
                | ReplayOutcome::Rejected { .. }
                | ReplayOutcome::Failed { .. }
        ) {
            let _ = owner.deliveries.take(id, now);
        }
    }
}
