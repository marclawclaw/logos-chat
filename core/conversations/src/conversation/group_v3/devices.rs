//! Sees to it that every installation of a member's account has a seat.
//!
//! An account can start using another computer at any time, for example in place of one that was
//! lost. Any member then adds it, so the person is in on both without being invited again. The
//! account's own installations go first, then the admins, then everybody else, one after the
//! other, so that they don't all commit at once.
//!
//! Where the roles leave it to an admin to add an installation, a member who is none shows the
//! account's own word for it: see [`ProofKind::Device`](super::roles::ProofKind).

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use tracing::warn;

use super::additions::{FIRST_RETRY, LAST_RETRY};
use super::roles::{self, Standing};
use super::{GroupV3ConvoData, SyncStatus};
use crate::conversation::mls_groups;
use crate::service_context::ServiceContext;
use crate::service_traits::AuthService as _;
use crate::{ExternalServices, IdentityProvider as _, ParticipantId, Signer, SignerKey};

/// How often we look for installations without a seat.
#[cfg(not(feature = "test-fast-commits"))]
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(feature = "test-fast-commits")]
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long each member leaves an addition to the one before it. Long enough to receive the commit.
#[cfg(not(feature = "test-fast-commits"))]
const TURN: Duration = Duration::from_secs(60);
#[cfg(feature = "test-fast-commits")]
const TURN: Duration = Duration::from_secs(3);

/// Nobody waits for more turns than this. Members who are away would hold up a large group, and of
/// several commits made at once the group keeps one anyway.
const MAX_TURNS: u32 = 5;

/// Installations of seated accounts that have no seat themselves.
#[derive(Default)]
pub(super) struct Devices {
    next_check: Duration,
    unseated: HashMap<SignerKey, Unseated>,
}

struct Unseated {
    participant: ParticipantId,
    since: Duration,
    /// When to try again after a failure, and the wait before that.
    retry: Option<(Duration, Duration)>,
}

impl Devices {
    /// Call when `signer` could not be added, for example for want of a key package.
    pub(super) fn failed(&mut self, signer: &SignerKey, now: Duration) {
        if let Some(unseated) = self.unseated.get_mut(signer) {
            let wait = unseated.retry.map_or(FIRST_RETRY, |(_, wait)| wait * 2);
            let wait = wait.min(LAST_RETRY);
            unseated.retry = Some((now + wait, wait));
        }
    }
}

/// The installations of `participant` that its account endorses, as far as we heard.
pub(super) fn known_signers<S: ExternalServices>(
    cx: &ServiceContext<S>,
    participant: &ParticipantId,
) -> Vec<SignerKey> {
    cx.auth.known_signers(participant).unwrap_or_else(|e| {
        warn!(%participant, error = %e, "can't tell a member's installations");
        Vec::new()
    })
}

impl GroupV3ConvoData {
    /// The installation we should commit to add now. One at a time, so one that can't be added
    /// holds up no other.
    pub(super) fn due_device<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
    ) -> Option<SignerKey> {
        if self.leaving.is_some()
            || !self.mls_group.is_active()
            || self.mls_group.pending_commit().is_some()
            || self.sync_status() == SyncStatus::Forked
        {
            return None;
        }
        let members = mls_groups::signers(&self.mls_group).ok()?;
        let now = cx.clock.now();
        if now >= self.devices.next_check {
            self.devices.next_check = now + CHECK_INTERVAL;
            self.find_unseated(cx, &members, now);
        }
        if self.devices.unseated.is_empty() {
            return None;
        }
        // An account that is out, or on its way, gets no seat for another installation.
        let mut staying: BTreeSet<_> = members.iter().map(|m| &m.participant_id).collect();
        for m in &members {
            let has_left = self
                .leaves
                .iter()
                .any(|l| l.signer() == m.signer.as_bytes());
            if has_left || self.wanted_removals.covers(&m.participant_id) {
                staying.remove(&m.participant_id);
            }
        }
        let own = cx.mls_identity.signer_key();
        let standing = Standing::of(&self.mls_group);
        let (admins, everybody) = (standing.admins(), roles::knows_devices(&self.mls_group));
        let mut due: Vec<_> = self
            .devices
            .unseated
            .iter()
            .filter(|(_, unseated)| staying.contains(&unseated.participant))
            .filter(|(signer, _)| !members.iter().any(|m| m.signer == **signer))
            .filter(|(signer, _)| !self.addition_awaits_finality(signer))
            .filter(|(_, unseated)| {
                let participant = &unseated.participant;
                let mut able: Vec<_> = members
                    .iter()
                    .filter(|m| {
                        everybody
                            || admins.contains(&m.participant_id)
                            || standing.lets_anybody_add(participant)
                    })
                    .collect();
                able.sort_unstable_by_key(|m| {
                    let place = (
                        m.participant_id != *participant,
                        !admins.contains(&m.participant_id),
                    );
                    (place, m.signer.as_bytes())
                });
                let turn = able.iter().position(|m| m.signer == *own);
                let has_come = |turn: usize| {
                    now >= unseated.since + TURN * (turn as u32).min(MAX_TURNS)
                        && unseated.retry.is_none_or(|(at, _)| now >= at)
                };
                turn.is_some_and(has_come)
            })
            .map(|(signer, unseated)| (unseated.since, signer.as_bytes(), signer))
            .collect();
        due.sort_unstable_by_key(|(since, bytes, _)| (*since, *bytes));
        due.first().map(|(_, _, signer)| (*signer).clone())
    }

    fn find_unseated<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        members: &[Signer],
        now: Duration,
    ) {
        let accounts: BTreeSet<_> = members.iter().map(|m| &m.participant_id).collect();
        let mut before = std::mem::take(&mut self.devices.unseated);
        for participant in accounts {
            for signer in known_signers(cx, participant) {
                if members.iter().any(|m| m.signer == signer) {
                    continue;
                }
                let unseated = before.remove(&signer).unwrap_or_else(|| Unseated {
                    participant: participant.clone(),
                    since: now,
                    retry: None,
                });
                self.devices.unseated.insert(signer, unseated);
            }
        }
    }
}
