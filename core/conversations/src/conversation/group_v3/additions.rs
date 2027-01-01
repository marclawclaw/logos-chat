//! Sees to it that an addition happens.
//!
//! Of several commits made at once, the group finalizes one and drops the others, and the smaller
//! side of a split group loses what it did since the split. Both can lose an addition, so the
//! member who asked for it then sends it again.

use std::collections::HashMap;
use std::time::Duration;

use openmls::group::{MlsGroup, StagedCommit};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{DeferredCommit, GroupV3ConvoData, SyncStatus, readd, removals};
use crate::conversation::mls_groups;
use crate::service_context::ServiceContext;
use crate::{
    ChatError, ExternalServices, Observation, ParticipantId, Signer, SignerKey, SignerRef,
};

/// How long we keep asking, and how long we remember an addition that took effect.
const ASK_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const APPLIED_ADDITION_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// The wait after an addition that could not be sent, for example for want of a key package.
pub(super) const FIRST_RETRY: Duration = Duration::from_secs(60);
pub(super) const LAST_RETRY: Duration = Duration::from_secs(60 * 60);

/// Additions the user asked for.
#[derive(Default)]
pub(super) struct WantedAdditions {
    wanted: HashMap<SignerKey, Addition>,
    /// When to try again after a failure, and the wait before that.
    retry: Option<(Duration, Duration)>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Addition {
    participant: ParticipantId,
    asked: Duration,
    /// The epoch the member is in since, and when it began.
    applied: Option<(u64, Duration)>,
}

/// [`WantedAdditions`] as stored with the group, by signer key.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct StoredAdditions(Vec<(Vec<u8>, Addition)>);

impl WantedAdditions {
    pub(super) fn stored(&self) -> StoredAdditions {
        let wanted = self.wanted.iter();
        StoredAdditions(
            wanted
                .map(|(signer, addition)| (signer.as_bytes().to_vec(), addition.clone()))
                .collect(),
        )
    }

    pub(super) fn restore(stored: StoredAdditions) -> Self {
        let wanted = stored.0.into_iter();
        Self {
            wanted: wanted
                .map(|(key, addition)| (SignerKey::from(key.as_slice()), addition))
                .collect(),
            retry: None,
        }
    }

    /// What to ask again on the branch we move to, which shares our epochs up to `shared`. Only what
    /// took effect after that is missing there. An earlier addition is not: if the member isn't on
    /// that branch, somebody there removed them.
    pub(super) fn carried_over(mut self, shared: Option<u64>) -> Self {
        self.wanted
            .retain(|_, addition| match (addition.applied, shared) {
                (None, _) => true,
                (Some((epoch, _)), Some(shared)) => epoch > shared,
                (Some(_), None) => false,
            });
        for addition in self.wanted.values_mut() {
            addition.applied = None;
        }
        self
    }

    /// Drops the additions of `signers`. Returns whether there were any.
    pub(super) fn forget(&mut self, signers: &[SignerRef]) -> bool {
        let before = self.wanted.len();
        self.wanted.retain(|signer, _| !signers.contains(&signer));
        self.wanted.len() != before
    }

    pub(super) fn failed(&mut self, now: Duration) {
        let wait = self.retry.map_or(FIRST_RETRY, |(_, wait)| wait * 2);
        let wait = wait.min(LAST_RETRY);
        self.retry = Some((now + wait, wait));
    }

    pub(super) fn sent(&mut self) {
        self.retry = None;
    }
}

/// Whom `commit` removes from `group` for good.
pub(super) fn removed_signers(group: &MlsGroup, commit: &StagedCommit) -> Vec<SignerKey> {
    let readded = readd::readded_signers(group, commit);
    commit
        .remove_proposals()
        .filter_map(|p| group.member_at(p.remove_proposal().removed()))
        .map(|member| member.signature_key)
        .filter(|key| !readded.contains(key))
        .map(|key| SignerKey::from(key.as_slice()))
        .collect()
}

impl GroupV3ConvoData {
    /// Call after an addition of `signers` was queued.
    pub(super) fn want_added<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        signers: &[Signer],
    ) {
        let asked = cx.clock.now();
        for Signer {
            signer,
            participant_id,
            ..
        } in signers
        {
            let addition = Addition {
                participant: participant_id.clone(),
                asked,
                applied: None,
            };
            self.additions
                .wanted
                .entry(signer.clone())
                .or_insert(addition);
        }
    }

    /// The signers we should commit to add now.
    pub(super) fn due_additions<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
    ) -> Vec<SignerKey> {
        if self.additions.wanted.is_empty()
            || self.leaving.is_some()
            || !self.mls_group.is_active()
            || self.mls_group.pending_commit().is_some()
            || self.sync_status() == SyncStatus::Forked
        {
            return Vec::new();
        }
        let members = match mls_groups::signers(&self.mls_group) {
            Ok(members) => members,
            Err(e) => {
                warn!(convo = %self.convo_id, error = %e, "can't read the members");
                return Vec::new();
            }
        };
        let (epoch, now) = (self.mls_group.epoch().as_u64(), cx.clock.now());
        self.additions.wanted.retain(|signer, addition| {
            if members.iter().any(|m| m.signer == *signer) {
                let (_, since) = *addition.applied.get_or_insert((epoch, now));
                return now < since + APPLIED_ADDITION_KEPT;
            }
            // Once in and now gone: somebody removed them.
            addition.applied.is_none() && now < addition.asked + ASK_FOR
        });
        if self.additions.retry.is_some_and(|(at, _)| now < at) {
            return Vec::new();
        }
        let wanted = self.additions.wanted.iter();
        wanted
            .filter(|(signer, addition)| {
                addition.applied.is_none() && !self.addition_awaits_finality(signer)
            })
            .map(|(signer, _)| signer.clone())
            .collect()
    }

    /// Whether another member's commit that we hold adds `signer`.
    pub(super) fn addition_awaits_finality(&self, signer: &SignerKey) -> bool {
        self.deferred_commits.values().any(|deferred| {
            matches!(deferred, DeferredCommit::Staged(commit)
                if removals::invited_signers(commit, &[]).contains(signer))
        })
    }

    /// Whether we keep asking to add `signer`.
    pub(super) fn wants_added(&self, signer: &SignerKey) -> bool {
        self.additions.wanted.contains_key(signer)
    }

    /// Gives up on adding `signers`, which the roles forbid by now.
    pub(super) fn give_up_additions(&mut self, signers: &[SignerKey]) -> Observation {
        let lost = signers.iter().filter_map(|signer| {
            let addition = self.additions.wanted.remove(signer)?;
            Some(Signer {
                signer: signer.clone(),
                participant_id: addition.participant,
            })
        });
        Observation::InviteLost(lost.collect())
    }

    /// Takes back an addition that has yet to happen. Errs if it can't be taken back any more, or if
    /// there is none.
    pub(super) fn withdraw_addition(&mut self, signers: &[SignerRef]) -> Result<(), ChatError> {
        if self.mls_group.pending_commit().is_none() && self.additions.forget(signers) {
            return Ok(());
        }
        Err(ChatError::NotAGroupMember)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pax was added before the split, Mira after it, and Raya's addition is still to happen. Only
    /// Pax can have been removed on the other branch.
    #[test]
    fn a_member_the_other_branch_may_have_removed_is_not_added_again() {
        let [pax, mira, raya] =
            ["pax", "mira", "raya"].map(|name| SignerKey::from(name.as_bytes()));
        let participant = ParticipantId::from(b"someone".as_slice());
        let at = |epoch| Addition {
            participant: participant.clone(),
            asked: Duration::ZERO,
            applied: Some((epoch, Duration::ZERO)),
        };
        let asked = Addition {
            participant: participant.clone(),
            asked: Duration::ZERO,
            applied: None,
        };
        let additions = || WantedAdditions {
            wanted: [
                (pax.clone(), at(3)),
                (mira.clone(), at(4)),
                (raya.clone(), asked.clone()),
            ]
            .into(),
            retry: None,
        };
        let kept = |shared| {
            let mut kept: Vec<_> = additions()
                .carried_over(shared)
                .wanted
                .into_keys()
                .collect();
            kept.sort_unstable_by_key(|signer| signer.to_string());
            kept
        };
        assert_eq!(kept(Some(3)), [mira.clone(), raya.clone()]);
        assert_eq!(kept(None), std::slice::from_ref(&raya));
    }
}
