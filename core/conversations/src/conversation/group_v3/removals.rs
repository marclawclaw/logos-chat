//! Sees to it that a removal happens.
//!
//! Of several commits made at once, the group finalizes one and drops the others, so a removal
//! can be lost. The member who asked for it then sends it again. A signer whose account revoked
//! it is removed too, without anyone asking.
//!
//! Which commit wins is unchanged, so members without this still finalize the same one.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use openmls::group::{MlsGroup, StagedCommit};

use crate::conversation::mls_groups;
use crate::identity::AuthStatus;
use crate::service_context::ServiceContext;
use crate::{ExternalServices, IdentityProvider as _, ParticipantId, Signer, SignerKey, SignerRef};

use super::roles::{Standing, participant_of};
use super::{DeferredCommit, GroupV3ConvoData, SyncStatus, devices, readd};

/// How often we ask whether an account revoked a member.
#[cfg(not(feature = "test-fast-commits"))]
const REVOCATION_CHECK_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(feature = "test-fast-commits")]
const REVOCATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long each admin leaves the removal of a revoked signer to the one before it, so that the
/// admins don't all commit at once. Long enough to receive that commit.
#[cfg(not(feature = "test-fast-commits"))]
const REVOCATION_TURN: Duration = Duration::from_secs(60);
#[cfg(feature = "test-fast-commits")]
const REVOCATION_TURN: Duration = Duration::from_secs(3);

/// How long we remember a removal that took effect. A fork can undo it: the branch we are
/// re-added to may still have the member.
const APPLIED_REMOVAL_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a revoked signer keeps its seat for the sake of its account's next one, which would
/// have to be invited again once the account has no seat left. Nothing is sent meanwhile.
const REPLACEMENT_WAIT: Duration = Duration::from_secs(10 * 60);

/// Removals the user asked for, each with the time since when the member is out.
#[derive(Default)]
pub(super) struct WantedRemovals {
    signers: HashMap<SignerKey, Option<Duration>>,
    /// Accounts to be out with all their installations, those that somebody adds meanwhile
    /// included.
    participants: HashMap<ParticipantId, Option<Duration>>,
}

/// [`WantedRemovals`] as stored with the group: each signer's key or participant, and the time
/// since the Unix epoch.
pub(super) type StoredRemovals = Vec<(Vec<u8>, Option<Duration>)>;

impl WantedRemovals {
    pub(super) fn stored_signers(&self) -> StoredRemovals {
        let signers = self.signers.iter();
        signers
            .map(|(signer, out_since)| (signer.as_bytes().to_vec(), *out_since))
            .collect()
    }

    pub(super) fn stored_participants(&self) -> StoredRemovals {
        let participants = self.participants.iter();
        participants
            .map(|(participant, out_since)| (participant.as_bytes().to_vec(), *out_since))
            .collect()
    }

    pub(super) fn restore(signers: StoredRemovals, participants: StoredRemovals) -> Self {
        let signers = signers.into_iter();
        let participants = participants.into_iter();
        Self {
            signers: signers
                .map(|(key, out)| (SignerKey::from(key.as_slice()), out))
                .collect(),
            participants: participants
                .map(|(id, out)| (ParticipantId::from(id.as_slice()), out))
                .collect(),
        }
    }

    /// Whether `participant` is to be out for good.
    pub(super) fn covers(&self, participant: &ParticipantId) -> bool {
        self.participants.contains_key(participant)
    }

    fn clear(&mut self) {
        self.signers.clear();
        self.participants.clear();
    }
}

/// Whom `commit` adds, other than the `readded`: a re-add repairs a member who is still in.
pub(super) fn invited_signers(commit: &StagedCommit, readded: &[Vec<u8>]) -> Vec<SignerKey> {
    commit
        .add_proposals()
        .map(|add| SignerKey::from(add.add_proposal().key_package().leaf_node()))
        .filter(|signer| !readded.iter().any(|key| key == signer.as_bytes()))
        .collect()
}

/// The participants who get their first seat with `commit`.
pub(super) fn joining_participants(group: &MlsGroup, commit: &StagedCommit) -> Vec<ParticipantId> {
    let seated = Standing::of(group).seated;
    commit
        .add_proposals()
        .map(|add| participant_of(add.add_proposal().key_package().leaf_node().credential()))
        .filter(|participant| !seated.contains(participant))
        .collect()
}

/// When to look for revoked signers, and since when there is one.
#[derive(Default)]
pub(super) struct Revocations {
    next_check: Duration,
    revoked: Vec<SignerKey>,
    /// The revoked ones whose account has an installation without a seat.
    replaced: Vec<SignerKey>,
    since: Duration,
}

impl GroupV3ConvoData {
    /// Call after a removal of `signers` was queued.
    pub(super) fn want_removed(&mut self, signers: &[SignerRef]) {
        for &signer in signers {
            self.wanted_removals.signers.insert(signer.clone(), None);
        }
        // Whoever asked for every seat of an account wants the account out. A revoked seat says
        // nothing of the kind.
        let is_wanted = |m: &Signer| {
            signers.contains(&&m.signer) && !self.revocations.revoked.contains(&m.signer)
        };
        let Ok(members) = mls_groups::signers(&self.mls_group) else {
            return;
        };
        let (wanted, kept): (Vec<_>, Vec<_>) = members.into_iter().partition(is_wanted);
        for Signer { participant_id, .. } in wanted {
            if !kept.iter().any(|m| m.participant_id == participant_id) {
                let participants = &mut self.wanted_removals.participants;
                participants.insert(participant_id, None);
            }
        }
    }

    /// Call after merging the commit that invited `signers` and gave `participants` a seat again:
    /// they are welcome.
    pub(super) fn forgive_invited(
        &mut self,
        signers: &[SignerKey],
        participants: &[ParticipantId],
    ) {
        for signer in signers {
            self.wanted_removals.signers.remove(signer);
        }
        for participant in participants {
            self.wanted_removals.participants.remove(participant);
        }
    }

    /// The members we should commit to remove now.
    pub(super) fn due_removals<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
    ) -> Vec<SignerKey> {
        if self.leaving.is_some()
            || !self.mls_group.is_active()
            || self.mls_group.pending_commit().is_some()
            || self.sync_status() == SyncStatus::Forked
        {
            return Vec::new();
        }
        let Ok(members) = mls_groups::signers(&self.mls_group) else {
            return Vec::new();
        };
        // Everybody would refuse a removal by somebody who is no admin, or no longer one.
        if self.require_admin().is_err() {
            self.wanted_removals.clear();
            return Vec::new();
        }
        let now = cx.clock.now();

        let mut due = self.due_revocations(cx, &members, now);
        self.wanted_removals
            .participants
            .retain(|participant, out_since| {
                let mut seats = members
                    .iter()
                    .filter(|m| m.participant_id == *participant)
                    .map(|m| m.signer.clone())
                    .peekable();
                if seats.peek().is_some() {
                    *out_since = None;
                    due.extend(seats);
                    return true;
                }
                now < *out_since.get_or_insert(now) + APPLIED_REMOVAL_KEPT
            });
        self.wanted_removals.signers.retain(|signer, out_since| {
            if members.iter().any(|m| m.signer == *signer) {
                *out_since = None;
                due.push(signer.clone());
                return true;
            }
            now < *out_since.get_or_insert(now) + APPLIED_REMOVAL_KEPT
        });
        let mut seen = HashSet::new();
        due.retain(|signer| seen.insert(signer.clone()) && !self.removal_awaits_finality(signer));
        due
    }

    /// Revoked members, once it is our turn to remove them.
    fn due_revocations<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        members: &[Signer],
        now: Duration,
    ) -> Vec<SignerKey> {
        let admins = Standing::of(&self.mls_group).admins();
        let check = &mut self.revocations;
        if now >= check.next_check {
            check.next_check = now + REVOCATION_CHECK_INTERVAL;
            // Only an explicit revocation counts. A directory that lost an account, or can't be
            // reached, must not empty the group.
            let revoked: Vec<_> = members
                .iter()
                .filter(|m| m.auth_status(&cx.auth) == AuthStatus::Revoked)
                .map(|m| m.signer.clone())
                .collect();
            if check.revoked.is_empty() {
                check.since = now;
            }
            let is_replaced = |m: &&Signer| {
                revoked.contains(&m.signer)
                    && devices::known_signers(cx, &m.participant_id)
                        .iter()
                        .any(|signer| !members.iter().any(|m| m.signer == *signer))
            };
            let replaced = members.iter().filter(is_replaced);
            check.replaced = replaced.map(|m| m.signer.clone()).collect();
            check.revoked = revoked;
        }

        let mut valid: Vec<_> = members
            .iter()
            .filter(|m| admins.contains(&m.participant_id))
            .map(|m| &m.signer)
            .filter(|signer| !check.revoked.contains(signer))
            .collect();
        valid.sort_unstable_by_key(|signer| signer.as_bytes());
        // A revoked member has no turn.
        let own = cx.mls_identity.signer_key();
        let Some(turn) = valid.iter().position(|signer| *signer == own) else {
            return Vec::new();
        };
        if now < check.since + REVOCATION_TURN * turn as u32 {
            return Vec::new();
        }
        // The last seat of an account stays until the installation that replaces it has one.
        let awaits_next = |seat: &Signer| {
            check.replaced.contains(&seat.signer)
                && now < check.since + REPLACEMENT_WAIT
                && !members.iter().any(|m| {
                    m.participant_id == seat.participant_id && !check.revoked.contains(&m.signer)
                })
        };
        members
            .iter()
            .filter(|m| check.revoked.contains(&m.signer) && !awaits_next(m))
            .map(|m| m.signer.clone())
            .collect()
    }

    /// Whether another member's commit that we hold removes `signer` for good.
    fn removal_awaits_finality(&self, signer: &SignerKey) -> bool {
        self.deferred_commits.values().any(|deferred| {
            let DeferredCommit::Staged(commit) = deferred else {
                return false;
            };
            let removes = commit
                .remove_proposals()
                .filter_map(|p| self.mls_group.member_at(p.remove_proposal().removed()))
                .any(|m| m.signature_key == signer.as_bytes());
            removes
                && !readd::readded_signers(&self.mls_group, commit)
                    .iter()
                    .any(|key| key == signer.as_bytes())
        })
    }
}
