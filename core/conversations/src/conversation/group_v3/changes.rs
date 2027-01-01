//! Changes to a group's name, description, roles and invite policy.
//!
//! - A change stays in the queue until the group holds it or it can't be made any more, and the app
//!   is told which. Losing to another member's commit only makes it wait for the next epoch.
//! - The newest of two changes to one thing replaces the older, of which nothing more is said.
//! - Every change queued goes into one commit, made while no other commit is under way.

use openmls::group::MlsGroup;
use tracing::{info, warn};

use crate::conversation::direct::DIRECT_NAME;
use crate::conversation::mls_extensions::{ConvoMetaInfo, Roles};
use crate::conversation::mls_groups;
use crate::conversation::mls_utils::EpochFingerprint;
use crate::identity::AuthStatus;
use crate::service_context::TxContext;
use crate::types::{ChangeFailure, GroupChange, Role};
use crate::{
    ChatError, ConvoOutcome, ExternalServices, Observation, ParticipantId, Signer, SignerKey,
};

use super::GroupV3ConvoData;
use super::roles::{Changes, Standing};
use super::sync_state::SyncStatus;

/// Whether `a` and `b` change the same thing.
fn is_same_subject(a: &GroupChange, b: &GroupChange) -> bool {
    match (a, b) {
        (GroupChange::Role { participant: a, .. }, GroupChange::Role { participant: b, .. }) => {
            a == b
        }
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

/// The group's details as the changes before one leave them.
struct Draft {
    info: ConvoMetaInfo,
    standing: Standing,
}

impl Draft {
    fn of(group: &MlsGroup) -> Self {
        Self {
            info: mls_groups::info(group).unwrap_or_else(|| ConvoMetaInfo::new("", "")),
            standing: Standing::of(group),
        }
    }

    /// Makes `change`, and returns whether there was anything to make.
    fn apply(&mut self, change: &GroupChange) -> Result<bool, ChangeFailure> {
        let roles = match change {
            GroupChange::Metadata { name, desc } => {
                let is_new = self.info.name != *name || self.info.desc != *desc;
                self.info.name.clone_from(name);
                self.info.desc.clone_from(desc);
                return Ok(is_new);
            }
            GroupChange::Role { participant, role } => {
                let mut roles = self.standing.effective();
                if !self.standing.seated.contains(participant) {
                    return Err(ChangeFailure::NotAGroupMember);
                }
                match role {
                    Role::Admin => roles.admins.insert(participant.clone()),
                    Role::Member => roles.admins.remove(participant),
                };
                // With nobody on the list everybody would be an admin again.
                if roles.admins.is_empty() {
                    return Err(ChangeFailure::LastAdmin);
                }
                roles
            }
            GroupChange::InvitePolicy(invite_policy) => Roles {
                invite_policy: *invite_policy,
                ..self.standing.effective()
            },
        };
        let is_new = roles != self.standing.effective();
        if is_new {
            self.standing.roles = Some(roles.clone());
            self.info.roles = Some(roles);
        }
        Ok(is_new)
    }
}

impl From<ChangeFailure> for ChatError {
    fn from(failure: ChangeFailure) -> Self {
        match failure {
            ChangeFailure::NotAnAdmin => Self::NotAnAdmin,
            ChangeFailure::NotAGroupMember | ChangeFailure::Closed => Self::NotAGroupMember,
            ChangeFailure::LastAdmin => Self::LastAdmin,
            ChangeFailure::Other(reason) => Self::Generic(reason),
        }
    }
}

impl GroupV3ConvoData {
    /// Whether this is a direct conversation: what a DirectV2 makes, for its creator as for the
    /// peer it invites.
    pub(super) fn is_direct(&self) -> bool {
        let is_named = mls_groups::info(&self.mls_group).is_some_and(|info| {
            info.name == DIRECT_NAME && info.desc.is_empty() && info.roles.is_none()
        });
        is_named && Standing::of(&self.mls_group).seated.len() == 2
    }

    /// Fails for a direct conversation, where `op` means nothing.
    pub(super) fn refuse_direct(&self, op: &str) -> Result<(), ChatError> {
        if self.is_direct() {
            return Err(ChatError::UnsupportedFunction(
                self.convo_id.clone(),
                op.into(),
            ));
        }
        Ok(())
    }

    /// Queues `change` and commits it, at once if nothing else is under way.
    pub(super) fn change_details<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        change: GroupChange,
    ) -> Result<(), ChatError> {
        self.refuse_direct("Change details")?;
        self.require_admin()?;
        Draft::of(&self.mls_group).apply(&change)?;
        self.vouch_for_admin(cx, &change)?;

        self.changes.retain(|held| !is_same_subject(held, &change));
        self.changes.push(change);
        if self.is_free_to_commit() {
            self.commit_changes(cx)?;
        }
        Ok(())
    }

    /// Whether a commit of ours would compete with none.
    pub(super) fn is_free_to_commit(&self) -> bool {
        self.mls_group.pending_commit().is_none()
            && self.deferred_commits.is_empty()
            && matches!(self.sync_status(), SyncStatus::Unknown | SyncStatus::Synced)
    }

    /// Reports the queued changes the group holds and those that can't be made any more, and
    /// commits the rest once nothing else is under way.
    pub(super) fn advance_changes<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
    ) -> Vec<Observation> {
        // Until ours lands or loses, what the group holds says nothing of a change.
        if self.changes.is_empty() || self.mls_group.pending_commit().is_some() {
            return Vec::new();
        }
        let mut observations = Vec::new();
        let mut draft = Draft::of(&self.mls_group);
        for change in std::mem::take(&mut self.changes) {
            let made = match draft.apply(&change) {
                Ok(false) => Ok(()),
                Ok(true) if self.require_admin().is_ok() => {
                    self.changes.push(change);
                    continue;
                }
                Ok(true) => Err(ChangeFailure::NotAnAdmin),
                Err(failure) => Err(failure),
            };
            observations.push(Observation::ChangeSettled { change, made });
        }
        if !self.changes.is_empty()
            && self.is_free_to_commit()
            && let Err(e) = self.commit_changes(cx)
        {
            warn!(convo = %self.convo_id, error = %e, "could not change the group's details");
            observations.extend(self.fail_changes(ChangeFailure::Other(e.to_string())));
        }
        observations
    }

    /// Gives up on every queued change.
    pub(super) fn fail_changes(&mut self, failure: ChangeFailure) -> Vec<Observation> {
        std::mem::take(&mut self.changes)
            .into_iter()
            .map(|change| Observation::ChangeSettled {
                change,
                made: Err(failure.clone()),
            })
            .collect()
    }

    fn commit_changes<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
    ) -> Result<(), ChatError> {
        let mut draft = Draft::of(&self.mls_group);
        let mut is_new = false;
        for change in &self.changes {
            self.vouch_for_admin(cx, change)?;
            is_new |= draft.apply(change)?;
        }
        if !is_new {
            return Ok(());
        }
        let changes = Changes {
            details: Some(mls_groups::extensions_with_info(
                &self.mls_group,
                &draft.info,
            )?),
            ..Changes::default()
        };
        let (commit, _) = self.stage_changes(cx, changes)?;
        self.send_pending_commit(cx, commit)?;
        self.defer_pending_commit(cx.services, vec![])?;
        info!(convo = %self.convo_id, "a change to the group's details committed");
        Ok(())
    }

    /// Fails if `change` would make an admin of an installation that only claims to be the
    /// participant's: whoever may invite can seat one.
    fn vouch_for_admin<S: ExternalServices>(
        &self,
        cx: &TxContext<'_, S>,
        change: &GroupChange,
    ) -> Result<(), ChatError> {
        let GroupChange::Role {
            participant,
            role: Role::Admin,
        } = change
        else {
            return Ok(());
        };
        for signer in self.signers_of(participant)? {
            if signer.auth_status(&cx.services.auth) != AuthStatus::Valid {
                return Err(ChatError::Auth(
                    signer.signer.to_string(),
                    participant.to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Each installation of `participant` in the group.
    pub(super) fn signers_of(&self, participant: &ParticipantId) -> Result<Vec<Signer>, ChatError> {
        Ok(mls_groups::signers(&self.mls_group)?
            .into_iter()
            .filter(|signer| signer.participant_id == *participant)
            .collect())
    }

    /// Finalizes a commit, and reports what came of it for the group's details and for an invite
    /// of ours that lost to it.
    pub(super) fn land_commit<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        fingerprint: &EpochFingerprint,
    ) -> Result<ConvoOutcome, ChatError> {
        let before = mls_groups::info(&self.mls_group);
        let seated = self.signer_keys();
        // One we re-add holds a seat already: it asks again by itself.
        let mut invited = mls_groups::pending_signers(&self.mls_group)?;
        invited.retain(|signer| !seated.contains(&signer.signer));

        let mut outcome = self.finalize_deferred_commit(cx, fingerprint)?;

        if mls_groups::info(&self.mls_group) != before {
            outcome.observations.push(Observation::DetailsChanged);
        }
        let seated: Vec<SignerKey> = self.signer_keys();
        // The rest we invite again.
        invited
            .retain(|signer| !seated.contains(&signer.signer) && !self.wants_added(&signer.signer));
        if !invited.is_empty() {
            outcome.observations.push(Observation::InviteLost(invited));
        }
        Ok(outcome)
    }
}
