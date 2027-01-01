//! Sends an invitation again until the one invited is heard from.
//!
//! An invitation travels outside the group, so nothing else notices when it is lost. A client that
//! has joined refuses the copies.

use std::time::Duration;

use openmls::group::MlsGroup;
use serde::{Deserialize, Serialize};

use crate::inbox_v2::delivery_address_for;
use crate::{AddressedEnvelope, SignerKey};

const FIRST_WAIT: Duration = Duration::from_secs(60);
const LAST_WAIT: Duration = Duration::from_secs(6 * 60 * 60);
/// How long we keep trying.
const GIVE_UP_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Invitations we sent that nobody has answered yet.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Invitations(Vec<Invitation>);

#[derive(Debug, Serialize, Deserialize)]
struct Invitation {
    envelope: AddressedEnvelope,
    /// The epoch and fingerprint it admits to.
    state: (u64, String),
    /// When to send it again, and how long the wait before that was.
    due: Duration,
    wait: Duration,
    until: Duration,
}

impl Invitations {
    /// Call when `envelope` goes out.
    pub(super) fn sent(
        &mut self,
        envelope: AddressedEnvelope,
        state: (u64, String),
        now: Duration,
    ) {
        // A newer invitation makes an older one to the same signer useless.
        self.0
            .retain(|i| i.envelope.delivery_address != envelope.delivery_address);
        self.0.push(Invitation {
            envelope,
            state,
            due: now + FIRST_WAIT,
            wait: FIRST_WAIT,
            until: now + GIVE_UP_AFTER,
        });
    }

    /// Call when `signer` shows that they were in the state `fingerprint` at `epoch`. It ends only
    /// an invitation to that state: a forked member we invite again is still heard from its branch.
    pub(super) fn reached(&mut self, signer: &SignerKey, epoch: u64, fingerprint: &str) {
        if self.0.is_empty() {
            return;
        }
        let address = delivery_address_for(signer);
        self.0.retain(|i| {
            i.envelope.delivery_address != address || i.state.0 != epoch || i.state.1 != fingerprint
        });
    }

    /// The invitations to send again now.
    pub(super) fn due(&mut self, group: &MlsGroup, now: Duration) -> Vec<AddressedEnvelope> {
        if self.0.iter().all(|i| now < i.due) {
            return Vec::new();
        }
        let members: Vec<String> = group
            .members()
            .map(|m| delivery_address_for(&SignerKey::from(m.signature_key.as_slice())))
            .collect();
        // Whoever left again must not be let in by a late copy.
        self.0
            .retain(|i| now < i.until && members.contains(&i.envelope.delivery_address));
        let mut due = Vec::new();
        for invitation in self.0.iter_mut().filter(|i| now >= i.due) {
            invitation.wait = (invitation.wait * 2).min(LAST_WAIT);
            invitation.due = now + invitation.wait;
            due.push(invitation.envelope.clone());
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(signer: &SignerKey) -> AddressedEnvelope {
        AddressedEnvelope {
            delivery_address: delivery_address_for(signer),
            data: vec![1],
        }
    }

    fn state() -> (u64, String) {
        (2, "ours".into())
    }

    #[test]
    fn hearing_from_one_ends_only_their_invitation() {
        let (pax, mira) = (SignerKey::from(&b"pax"[..]), SignerKey::from(&b"mira"[..]));
        let mut invitations = Invitations::default();
        invitations.sent(envelope(&pax), state(), Duration::ZERO);
        invitations.sent(envelope(&mira), state(), Duration::ZERO);

        invitations.reached(&pax, 2, "another branch");
        assert_eq!(invitations.0.len(), 2);
        invitations.reached(&pax, 2, "ours");

        let left: Vec<_> = invitations.0.iter().map(|i| &i.envelope).collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].delivery_address, delivery_address_for(&mira));
    }

    #[test]
    fn a_second_invitation_replaces_the_first() {
        let pax = SignerKey::from(&b"pax"[..]);
        let mut invitations = Invitations::default();
        invitations.sent(envelope(&pax), state(), Duration::ZERO);
        invitations.sent(envelope(&pax), state(), Duration::from_secs(5));
        assert_eq!(invitations.0.len(), 1);
        assert_eq!(invitations.0[0].due, Duration::from_secs(5) + FIRST_WAIT);
    }
}
