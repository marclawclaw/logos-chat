//! Sees to it that a removal happens.
//!
//! Of several commits made at once, the group finalizes one and drops the others, so a removal
//! can be lost. The member who asked for it then sends it again. A signer whose account revoked
//! it is removed too, without anyone asking.
//!
//! Which commit wins is unchanged, so members without this still finalize the same one.

use std::collections::HashMap;
use std::time::Duration;

use openmls::group::StagedCommit;

use crate::conversation::mls_groups;
use crate::identity::AuthStatus;
use crate::service_context::ServiceContext;
use crate::{ExternalServices, IdentityProvider as _, Signer, SignerKey, SignerRef};

use super::roles::Standing;
use super::{DeferredCommit, GroupV3ConvoData, SyncStatus, readd};

/// How often we ask whether an account revoked a member.
const REVOCATION_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How long each admin leaves the removal of a revoked signer to the one before it, so that the
/// admins don't all commit at once. Long enough to receive that commit.
const REVOCATION_TURN: Duration = Duration::from_secs(60);

/// How long we remember a removal that took effect. A fork can undo it: the branch we are
/// re-added to may still have the member.
const APPLIED_REMOVAL_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// Removals the user asked for, each with the time since when the member is out.
#[derive(Default)]
pub(super) struct WantedRemovals(HashMap<SignerKey, Option<Duration>>);

/// [`WantedRemovals`] as stored with the group: each signer's key, and the time since the Unix
/// epoch.
pub(super) type StoredRemovals = Vec<(Vec<u8>, Option<Duration>)>;

impl WantedRemovals {
    pub(super) fn stored(&self) -> StoredRemovals {
        self.0
            .iter()
            .map(|(signer, out_since)| (signer.as_bytes().to_vec(), *out_since))
            .collect()
    }

    pub(super) fn restore(stored: StoredRemovals) -> Self {
        let signer = |key: Vec<u8>| SignerKey::from(key.as_slice());
        Self(
            stored
                .into_iter()
                .map(|(key, out)| (signer(key), out))
                .collect(),
        )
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

/// When to look for revoked signers, and since when there is one.
#[derive(Default)]
pub(super) struct Revocations {
    next_check: Duration,
    revoked: Vec<SignerKey>,
    since: Duration,
}

impl GroupV3ConvoData {
    /// Call after a removal of `signers` was queued.
    pub(super) fn want_removed(&mut self, signers: &[SignerRef]) {
        for &signer in signers {
            self.wanted_removals.0.insert(signer.clone(), None);
        }
    }

    /// Call after merging the commit that invited `signers`: they are welcome again.
    pub(super) fn forgive_invited(&mut self, signers: &[SignerKey]) {
        for signer in signers {
            self.wanted_removals.0.remove(signer);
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
            self.wanted_removals.0.clear();
            return Vec::new();
        }
        let now = cx.clock.now();

        let mut due = self.due_revocations(cx, &members, now);
        self.wanted_removals.0.retain(|signer, out_since| {
            if members.iter().any(|m| m.signer == *signer) {
                *out_since = None;
                if !due.contains(signer) {
                    due.push(signer.clone());
                }
                return true;
            }
            now < *out_since.get_or_insert(now) + APPLIED_REMOVAL_KEPT
        });
        due.retain(|signer| !self.removal_awaits_finality(signer));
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
        check
            .revoked
            .iter()
            .filter(|signer| members.iter().any(|m| m.signer == **signer))
            .cloned()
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
