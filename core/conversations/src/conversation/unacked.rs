//! Sends a GroupV1 or DirectV1 payload again until its receivers are known to have it.
//!
//! These conversations have no acknowledgements of their own. But each message names the last ones
//! its author saw, so a peer's next message tells which of ours arrived, and anything a peer sends
//! shows that they have joined. Until then the same bytes go out again, after longer and longer
//! waits. A client that has a payload already refuses the copy, released ones too.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::kv::ScopedKvStore;
use crate::{AddressedEnvelope, ChatError};

/// Under which key a conversation stores this in its scope. OpenMLS's own keys there are longer.
const KEY: &[u8] = b"unacked";

/// The wait before each copy, and so the number of copies. The first ones are close together,
/// because a receiver can't open a message any more once it has read 32 newer ones.
const WAITS: [Duration; 8] = [
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(8 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 60 * 60),
    Duration::from_secs(8 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
    Duration::from_secs(3 * 24 * 60 * 60),
];

/// Most payloads kept. Past it the oldest is given up.
const MAX_UNACKED: usize = 200;

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Unacked(Vec<Payload>);

#[derive(Debug, Serialize, Deserialize)]
struct Payload {
    what: What,
    envelope: AddressedEnvelope,
    /// Signature keys of the members who may still lack it.
    waiting_for: BTreeSet<Vec<u8>>,
    due: Duration,
    copies_sent: usize,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum What {
    /// Lets one member in. Anything that member sends acknowledges it.
    Invitation,
    /// A message, acknowledged when a peer names its id.
    Message(String),
}

impl Unacked {
    pub(super) fn load(kv: ScopedKvStore<'_>) -> Result<Self, ChatError> {
        match kv.get(KEY)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(ChatError::generic),
            None => Ok(Self::default()),
        }
    }

    pub(super) fn store(&self, kv: ScopedKvStore<'_>) -> Result<(), ChatError> {
        let bytes = serde_json::to_vec(self).map_err(ChatError::generic)?;
        Ok(kv.put(KEY, &bytes)?)
    }

    pub(super) fn invitation_sent(
        &mut self,
        envelope: AddressedEnvelope,
        signer: &[u8],
        now: Duration,
    ) {
        self.push(What::Invitation, envelope, [signer.to_vec()].into(), now);
    }

    pub(super) fn message_sent(
        &mut self,
        message_id: String,
        envelope: AddressedEnvelope,
        receivers: BTreeSet<Vec<u8>>,
        now: Duration,
    ) {
        self.push(What::Message(message_id), envelope, receivers, now);
    }

    /// The ids of the messages that somebody may still lack.
    pub(super) fn message_ids(&self) -> Vec<String> {
        let ids = self.0.iter().filter_map(|payload| match &payload.what {
            What::Message(id) => Some(id.clone()),
            What::Invitation => None,
        });
        ids.collect()
    }

    fn push(
        &mut self,
        what: What,
        envelope: AddressedEnvelope,
        waiting_for: BTreeSet<Vec<u8>>,
        now: Duration,
    ) {
        if waiting_for.is_empty() {
            return;
        }
        if self.0.len() == MAX_UNACKED {
            self.0.remove(0);
        }
        self.0.push(Payload {
            what,
            envelope,
            waiting_for,
            due: now + WAITS[0],
            copies_sent: 0,
        });
    }

    /// Call for each message from a peer: `signer` wrote it, and it names the messages `seen`.
    /// Returns whether that acknowledged anything.
    pub(super) fn heard<'a>(
        &mut self,
        signer: &[u8],
        seen: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let seen: BTreeSet<&str> = seen.into_iter().collect();
        let mut acknowledged = false;
        for payload in &mut self.0 {
            let has_it = match &payload.what {
                What::Invitation => true,
                What::Message(id) => seen.contains(id.as_str()),
            };
            acknowledged |= has_it && payload.waiting_for.remove(signer);
        }
        self.0.retain(|payload| !payload.waiting_for.is_empty());
        acknowledged
    }

    /// Call when the network refused a message, so it never went out.
    pub(super) fn forget(&mut self, message_id: &str) {
        self.0
            .retain(|payload| !matches!(&payload.what, What::Message(id) if id == message_id));
    }

    /// The payloads to send again now, oldest first.
    pub(super) fn take_due(&mut self, now: Duration) -> Vec<AddressedEnvelope> {
        let mut due = Vec::new();
        for payload in self.0.iter_mut().filter(|payload| payload.due <= now) {
            due.push(payload.envelope.clone());
            payload.copies_sent += 1;
            if let Some(wait) = WAITS.get(payload.copies_sent) {
                payload.due = now + *wait;
            }
        }
        self.0.retain(|payload| payload.copies_sent < WAITS.len());
        due
    }

    /// How long until the next copy is due.
    pub(super) fn next_in(&self, now: Duration) -> Option<Duration> {
        let due = self.0.iter().map(|payload| payload.due).min()?;
        Some(due.saturating_sub(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAX: &[u8] = b"pax";
    const RAYA: &[u8] = b"raya";

    fn envelope(byte: u8) -> AddressedEnvelope {
        AddressedEnvelope {
            delivery_address: "a".into(),
            data: vec![byte],
        }
    }

    fn sent(unacked: &mut Unacked, id: &str, byte: u8, to: &[&[u8]]) {
        let to = to.iter().map(|key| key.to_vec()).collect();
        unacked.message_sent(id.into(), envelope(byte), to, Duration::ZERO);
    }

    fn due(unacked: &mut Unacked, now: Duration) -> Vec<u8> {
        unacked.take_due(now).iter().map(|e| e.data[0]).collect()
    }

    #[test]
    fn a_message_goes_out_again_until_every_receiver_named_it() {
        let mut unacked = Unacked::default();
        sent(&mut unacked, "m1", 1, &[PAX, RAYA]);
        sent(&mut unacked, "m2", 2, &[PAX, RAYA]);
        assert!(unacked.heard(PAX, ["m1", "m2"]));
        assert!(unacked.heard(RAYA, ["m2"]));
        assert_eq!(due(&mut unacked, WAITS[0]), [1]);
        assert!(unacked.heard(RAYA, ["m1"]));
        assert_eq!(unacked.next_in(WAITS[0]), None);
    }

    #[test]
    fn anything_from_the_invited_ends_an_invitation() {
        let mut unacked = Unacked::default();
        unacked.invitation_sent(envelope(1), PAX, Duration::ZERO);
        assert!(!unacked.heard(RAYA, []));
        assert!(unacked.heard(PAX, []));
        assert_eq!(unacked.next_in(Duration::ZERO), None);
    }

    #[test]
    fn a_silent_receiver_gets_a_bounded_number_of_copies() {
        let mut unacked = Unacked::default();
        sent(&mut unacked, "m1", 1, &[PAX]);
        let mut now = Duration::ZERO;
        let mut copies = 0;
        while let Some(wait) = unacked.next_in(now) {
            now += wait;
            copies += unacked.take_due(now).len();
        }
        assert_eq!(copies, WAITS.len());
    }
}
