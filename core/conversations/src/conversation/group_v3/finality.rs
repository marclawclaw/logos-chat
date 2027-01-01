//! Tells GroupV3 which deferred commit to finalize, and when.
//!
//! Members that defer the same commits before the timeout finalize the same commit.
//! A member that is behind does not wait for the timeout.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::debug_data::DebugState;
use crate::conversation::mls_utils::EpochFingerprint;

/// Finalizes the commit with the lowest fingerprint, `timeout` after the first commit was deferred,
/// or at once the commit a peer reported as its state at the next epoch.
/// Members receive commits in different orders, but the same commits have the same lowest
/// fingerprint for every member.
pub(super) struct Timeout {
    timeout: Duration,
    /// When the lowest deferred commit is due. `None` while commits are deferred means the wait
    /// starts at the next check, see [`Self::start_over`].
    due: Option<Duration>,
    /// Commits deferred for the current epoch.
    deferred: BTreeSet<EpochFingerprint>,
}

/// What [`Timeout`] keeps across a restart. The timeout itself comes from the build.
#[derive(Serialize, Deserialize)]
pub(super) struct StoredTimeout {
    due: Option<Duration>,
    deferred: BTreeSet<EpochFingerprint>,
}

impl Timeout {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            due: None,
            deferred: BTreeSet::new(),
        }
    }

    pub(super) fn stored(&self) -> StoredTimeout {
        StoredTimeout {
            due: self.due,
            deferred: self.deferred.clone(),
        }
    }

    /// A timer of `timeout` that resumes what [`Self::stored`] kept.
    pub(super) fn restore(timeout: Duration, stored: StoredTimeout) -> Self {
        Self {
            timeout,
            due: stored.due,
            deferred: stored.deferred,
        }
    }

    /// Waits the whole timeout again for the commits already deferred. Time spent closed is no
    /// wait: peers may have finalized another commit meanwhile, and this member hears of it only
    /// once it is back.
    pub(super) fn start_over(&mut self) {
        self.due = None;
    }

    /// Call for every commit deferred for the current epoch.
    pub(super) fn defer(&mut self, fingerprint: EpochFingerprint, now: Duration) {
        self.due.get_or_insert(now + self.timeout);
        self.deferred.insert(fingerprint);
    }

    /// The commit to finalize, returned once, when it is due.
    /// Due at once if a peer reported it as its state after `epoch`.
    pub(super) fn finalized(
        &mut self,
        now: Duration,
        epoch: u64,
        peers: &DebugState,
    ) -> Option<EpochFingerprint> {
        if !self.deferred.is_empty() {
            self.due.get_or_insert(now + self.timeout);
        }
        let reported = self
            .deferred
            .iter()
            .find(|commit| peers.reported(epoch + 1, commit));
        let timed_out = || {
            self.due
                .filter(|due| *due <= now)
                .and_then(|_| self.deferred.first())
        };
        let fingerprint = reported.or_else(timed_out)?.clone();

        self.due = None;
        self.deferred.clear();
        Some(fingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(120);

    fn commit(byte: u8) -> EpochFingerprint {
        EpochFingerprint::try_from([byte; 7].as_slice()).unwrap()
    }

    /// Closed for an hour with a commit deferred: due on reopening only after the whole wait, and a
    /// rival heard within it still wins.
    #[test]
    fn a_wait_started_over_leaves_time_to_hear_a_rival() {
        let peers = DebugState::default();
        let mut before = Timeout::new(WAIT);
        before.defer(commit(2), Duration::ZERO);

        let reopened = Duration::from_secs(3600);
        let mut timeout = Timeout::restore(WAIT, before.stored());
        timeout.start_over();
        assert_eq!(timeout.finalized(reopened, 1, &peers), None);

        timeout.defer(commit(1), reopened + WAIT / 2);
        assert_eq!(timeout.finalized(reopened + WAIT / 2, 1, &peers), None);
        assert_eq!(
            timeout.finalized(reopened + WAIT, 1, &peers),
            Some(commit(1))
        );
    }
}
