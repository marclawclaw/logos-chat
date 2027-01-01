//! Leaving a group for good.
//!
//! - MLS lets nobody commit their own removal. The leaver signs a [`LeaveRequest`], sends it to the
//!   group, and is closed to the app from then on. Another member removes every installation of the
//!   leaver's participant.
//! - The leaver names the member it heard last to do so. If that one doesn't, the others follow in
//!   key order, each a [`LEAVE_TURN`] after the one before. Two who commit at once do no harm: one
//!   of the commits wins, as with any two.
//! - The commit carries the request, so a member who is no admin can make it, and nobody can make
//!   it without the leaver's signature. The signature names the leaver's leaf, so the request is
//!   worth nothing once the leaver has been invited again.
//! - The leaver stays on the group's address until it is removed, and asks again when the group
//!   moved on without removing it. Then it unsubscribes, and its tick ends.

use std::collections::BTreeSet;
use std::time::Duration;

use openmls::group::Member;
use openmls_traits::crypto::OpenMlsCrypto;
use openmls_traits::signatures::Signer as MlsSigner;
use prost::Message;
use prost::bytes::Bytes;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::identity::AuthStatus;
use crate::inbox_v2::CIPHER_SUITE;
use crate::service_context::{ServiceContext, TxContext};
use crate::service_traits::AuthService;
use crate::types::ChangeFailure;
use crate::utils::{blake2b_bytes, hash_size};
use crate::{
    ChatError, ConvoOutcome, ConvoStatus, DeliveryService as _, ExternalServices,
    IdentityProvider as _, Observation, ParticipantId, Signer, SignerKey,
};

use super::external::put_bytes;
use super::payloads::GroupV3Frame;
use super::roles::{Changes, ProofKind, Standing, keys_knowing_roles, participant_of};
use super::{GroupV3ConvoData, delivery_address_from_id};

const LEAVE_SIG_LABEL: &[u8] = b"logos-chat/leave-signature/v1";

/// How long each member gives the one before it to remove the leaver.
#[cfg(not(feature = "test-fast-commits"))]
const LEAVE_TURN: Duration = Duration::from_secs(120);
#[cfg(feature = "test-fast-commits")]
const LEAVE_TURN: Duration = Duration::from_secs(3);

/// How long a leaver waits before it asks again in the same epoch.
const LEAVE_RETRY: Duration = Duration::from_secs(600);

/// Asks the group to remove the sender's participant. Signed, as it goes on to other members in
/// the commit that answers it.
#[derive(Clone, PartialEq, Message)]
pub struct LeaveRequest {
    #[prost(bytes = "bytes", tag = "1")]
    pub signer_key: Bytes,
    /// Names the leaf to remove by a hash of its encryption key, which no later leaf has.
    #[prost(bytes = "bytes", tag = "2")]
    pub leaf: Bytes,
    /// The signature key of the member to do it first.
    #[prost(bytes = "bytes", tag = "3")]
    pub answerer: Bytes,
    #[prost(bytes = "bytes", tag = "4")]
    pub signature: Bytes,
}

impl LeaveRequest {
    fn signed_bytes(&self, convo_id: &str) -> Vec<u8> {
        let mut out = Vec::new();
        put_bytes(&mut out, LEAVE_SIG_LABEL);
        put_bytes(&mut out, convo_id.as_bytes());
        put_bytes(&mut out, &self.signer_key);
        put_bytes(&mut out, &self.leaf);
        put_bytes(&mut out, &self.answerer);
        out
    }

    /// Whether `member` signed this for the leaf it holds now.
    fn is_from(&self, crypto: &impl OpenMlsCrypto, convo_id: &str, member: &Member) -> bool {
        self.signer_key.as_ref() == member.signature_key
            && self.leaf == leaf_name(&member.encryption_key)
            && crypto
                .verify_signature(
                    CIPHER_SUITE.signature_algorithm(),
                    &self.signed_bytes(convo_id),
                    &self.signer_key,
                    &self.signature,
                )
                .is_ok()
    }

    /// Whether a commit that removes `removed` does what this asks and no more: it removes the
    /// signer's leaf, and maybe others of the same participant.
    ///
    /// Whoever may invite can seat a leaf under somebody else's name, and could have it ask for
    /// that person to leave. So it speaks for the others only if the auth service knows it. A
    /// service out of reach doesn't count against it: this member would be split from those who
    /// reached theirs.
    pub(super) fn covers(
        &self,
        crypto: &impl OpenMlsCrypto,
        auth: &impl AuthService,
        convo_id: &str,
        removed: &[Member],
    ) -> bool {
        let Some(signer) = removed.iter().find(|m| self.is_from(crypto, convo_id, m)) else {
            return false;
        };
        if removed.len() == 1 {
            return true;
        }
        let status = Signer::from_leaf(
            &signer.signature_key,
            signer.credential.serialized_content(),
        )
        .auth_status(auth);
        removed.iter().all(|m| m.credential == signer.credential)
            && matches!(status, AuthStatus::Valid | AuthStatus::Unknown)
    }
}

fn leaf_name(encryption_key: &[u8]) -> Bytes {
    blake2b_bytes::<hash_size::LeafName>(&[encryption_key])
        .to_vec()
        .into()
}

/// How far our own leaving has come.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Leaving {
    /// Since when we wait. `None` until the next tick after a restart.
    since: Option<Duration>,
    /// The epoch our last request went out in, and when.
    asked: Option<(u64, Duration)>,
    /// Nobody is left to remove us, so we are out as we are.
    is_done: bool,
}

/// Another member's request, until its leaf is gone.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct HeardLeave {
    request: Vec<u8>,
    signer_key: Vec<u8>,
    /// When it is our turn to remove the leaver.
    due: Duration,
}

impl HeardLeave {
    /// The leaver's key.
    pub(super) fn signer(&self) -> &[u8] {
        &self.signer_key
    }
}

/// How many turns the member at `place` in the order waits: one for the second, two for the third
/// and fourth, three for the next four. A group where most are away still gets there.
fn turns_before(place: usize) -> u32 {
    place.checked_ilog2().map_or(0, |log| log + 1)
}

impl GroupV3ConvoData {
    /// Whether the app is to treat the group as over: we left it or were removed.
    pub(super) fn is_closed(&self) -> bool {
        self.leaving.is_some() || !self.mls_group.is_active()
    }

    /// Whether nothing is left for us to do in the group.
    pub(super) fn is_out(&self) -> bool {
        !self.mls_group.is_active() || self.has_left_unremoved()
    }

    /// Whether we are out while the group still counts us in.
    pub(super) fn has_left_unremoved(&self) -> bool {
        self.leaving.as_ref().is_some_and(|leaving| leaving.is_done)
    }

    pub(super) fn convo_status(&self) -> ConvoStatus {
        if self.is_closed() {
            ConvoStatus::Closed
        } else {
            self.sync_status().convo_status()
        }
    }

    /// Leaves for good.
    pub(super) fn leave<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
    ) -> Result<(), ChatError> {
        self.refuse_direct("Leave")?;
        let own = self.own_participant()?;
        let standing = Standing::of(&self.mls_group);
        if standing.roles.is_some() && standing.seated.len() > 1 {
            let mut admins = standing.admins();
            admins.remove(&own);
            if admins.is_empty() {
                return Err(ChatError::LastAdmin);
            }
        }
        self.leaving = Some(Leaving {
            since: Some(cx.services.clock.now()),
            asked: None,
            is_done: false,
        });
        self.advance_leaving(cx)?;
        info!(convo = %self.convo_id, "left the group");
        Ok(())
    }

    /// Asks the others to remove us when they have yet to hear it in this epoch, and ends the wait
    /// once there is nobody to ask.
    pub(super) fn advance_leaving<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
    ) -> Result<(), ChatError> {
        if self.is_out() {
            return Ok(());
        }
        let now = cx.services.clock.now();
        let epoch = self.mls_group.epoch().as_u64();
        let own = self.own_participant()?;
        let answerer = self.first_answerer(&own)?;
        let has_siblings = self.signers_of(&own)?.len() > 1;
        let Some(leaving) = &mut self.leaving else {
            return Ok(());
        };
        let since = *leaving.since.get_or_insert(now);
        // Another installation of ours only has to hear of it.
        let is_alone = answerer.is_none();
        if is_alone && (!has_siblings || now >= since + LEAVE_RETRY) {
            leaving.is_done = true;
            return Ok(());
        }
        let is_asked = leaving
            .asked
            .is_some_and(|(asked_in, at)| asked_in == epoch && now < at + LEAVE_RETRY);
        if is_asked {
            return Ok(());
        }
        leaving.asked = Some((epoch, now));
        let request = self.sign_leave(cx.services, answerer.unwrap_or_default())?;
        self.send_frame(cx, GroupV3Frame::from_leave(request))?;
        Ok(())
    }

    fn sign_leave<S: ExternalServices>(
        &self,
        cx: &ServiceContext<S>,
        answerer: Vec<u8>,
    ) -> Result<LeaveRequest, ChatError> {
        let own = self
            .mls_group
            .member_at(self.mls_group.own_leaf_index())
            .ok_or(ChatError::NotAGroupMember)?;
        let mut request = LeaveRequest {
            signer_key: own.signature_key.into(),
            leaf: leaf_name(&own.encryption_key),
            answerer: answerer.into(),
            signature: Bytes::new(),
        };
        let signed = request.signed_bytes(&self.convo_id);
        request.signature = MlsSigner::sign(&cx.mls_identity, &signed)
            .map_err(|e| ChatError::generic(format!("{e:?}")))?
            .into();
        Ok(request)
    }

    /// The members who can remove `leaver`: everybody else whose client knows the request.
    fn answerers(&self, leaver: &ParticipantId) -> Result<BTreeSet<Vec<u8>>, ChatError> {
        let knowing = keys_knowing_roles(&self.mls_group)?;
        Ok(self
            .mls_group
            .members()
            .filter(|m| participant_of(&m.credential) != *leaver)
            .map(|m| m.signature_key)
            .filter(|key| knowing.contains(key))
            .collect())
    }

    /// The one of them we heard last, so most likely there.
    fn first_answerer(&self, own: &ParticipantId) -> Result<Option<Vec<u8>>, ChatError> {
        let heard = |key: &Vec<u8>| self.sync.last_heard(&SignerKey::from(key.as_slice()));
        Ok(self.answerers(own)?.into_iter().max_by_key(heard))
    }

    /// A member asks to be removed. One of our own participant's installations leaves for us too.
    pub(super) fn hear_leave<S: ExternalServices>(
        &mut self,
        cx: &mut ServiceContext<S>,
        sender: &Member,
        request: LeaveRequest,
    ) -> Result<ConvoOutcome, ChatError> {
        let now = cx.clock.now();
        if self.is_direct() || !request.is_from(&cx.crypto, &self.convo_id, sender) {
            debug!(convo = %self.convo_id, "ignoring a request to leave");
            return Ok(self.default_outcome());
        }
        let leaver = participant_of(&sender.credential);
        if leaver == self.own_participant()? {
            let signer = Signer::from_leaf(
                &sender.signature_key,
                sender.credential.serialized_content(),
            );
            if self.leaving.is_none() && signer.auth_status(&cx.auth) == AuthStatus::Valid {
                info!(convo = %self.convo_id, "another installation of ours left the group");
                // Its request covers us. We ask for ourselves only if that comes to nothing.
                self.leaving = Some(Leaving {
                    since: Some(now),
                    asked: Some((self.mls_group.epoch().as_u64(), now)),
                    is_done: false,
                });
            }
            return Ok(self.default_outcome());
        }

        let own = cx.mls_identity.signer_key().as_bytes().to_vec();
        let mut order: Vec<_> = self.answerers(&leaver)?.into_iter().collect();
        // Stable, so the rest stay in key order.
        order.sort_by_key(|key| key.as_slice() != request.answerer.as_ref());
        let Some(place) = order.iter().position(|key| *key == own) else {
            return Ok(self.default_outcome());
        };
        let mut due = now + LEAVE_TURN * turns_before(place);
        if let Some(held) = self
            .leaves
            .iter()
            .position(|held| held.signer_key == sender.signature_key)
        {
            due = due.min(self.leaves.swap_remove(held).due);
        }
        self.leaves.push(HeardLeave {
            request: request.encode_to_vec(),
            signer_key: sender.signature_key.clone(),
            due,
        });
        Ok(self.default_outcome())
    }

    /// Removes a member who asked to leave, once it is our turn and nothing else is under way.
    pub(super) fn answer_leaves<S: ExternalServices>(&mut self, cx: &mut TxContext<'_, S>) {
        if self.leaves.is_empty() {
            return;
        }
        let members: Vec<_> = self.mls_group.members().collect();
        let (crypto, convo_id) = (&cx.services.crypto, &self.convo_id);
        // A request lives as long as the leaf it was signed for.
        self.leaves.retain(|held| {
            let request = LeaveRequest::decode(held.request.as_slice()).ok();
            request.is_some_and(|r| members.iter().any(|m| r.is_from(crypto, convo_id, m)))
        });
        if !self.is_free_to_commit() {
            return;
        }
        let now = cx.services.clock.now();
        let Some(held) = self.leaves.iter_mut().find(|held| held.due <= now) else {
            return;
        };
        // Once more if this one comes to nothing.
        held.due = now + LEAVE_TURN;
        let signer_key = held.signer_key.clone();
        let request = held.request.clone();
        if let Err(e) = self.remove_leaver(cx, &signer_key, &request) {
            warn!(convo = %self.convo_id, error = %e, "could not remove a member who left");
        }
    }

    fn remove_leaver<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        signer_key: &[u8],
        request: &[u8],
    ) -> Result<(), ChatError> {
        let request = LeaveRequest::decode(request)?;
        let members: Vec<_> = self.mls_group.members().collect();
        let signer = members
            .iter()
            .find(|m| m.signature_key == signer_key)
            .ok_or(ChatError::NotAGroupMember)?;
        let auth_status = Signer::from_leaf(
            &signer.signature_key,
            signer.credential.serialized_content(),
        )
        .auth_status(&cx.services.auth);
        // Unless the auth service vouches for it, it speaks for itself alone. The other
        // installations ask for themselves.
        let speaks_for_all = auth_status == AuthStatus::Valid;
        let removed: BTreeSet<_> = members
            .iter()
            .filter(|m| {
                m.index == signer.index || (speaks_for_all && m.credential == signer.credential)
            })
            .map(|m| m.index)
            .collect();
        let changes = Changes {
            details: self.details_without_gone_admins(&removed)?,
            removed: removed.into_iter().collect(),
            proof: Some(ProofKind::Leave(request)),
            ..Changes::default()
        };
        let (commit, _) = self.stage_changes(cx, changes)?;
        self.send_pending_commit(cx, commit)?;
        self.defer_pending_commit(cx.services, vec![])?;
        info!(convo = %self.convo_id, "removing a member who left");
        Ok(())
    }

    /// Waits that ran while we were closed start over. Time spent closed is no wait: whoever was
    /// to go first may have, and we hear of it only now.
    pub(super) fn restart_leave_waits(&mut self, now: Duration) {
        if let Some(leaving) = &mut self.leaving {
            leaving.since = None;
            leaving.asked = None;
        }
        for held in &mut self.leaves {
            held.due = now + LEAVE_TURN;
        }
    }

    /// The last thing we do for a group we are out of.
    pub(super) fn close_down<S: ExternalServices>(
        &mut self,
        cx: &mut ServiceContext<S>,
    ) -> Vec<Observation> {
        if let Err(e) = cx.ds.unsubscribe(&delivery_address_from_id(&self.convo_id)) {
            warn!(convo = %self.convo_id, error = %e, "could not unsubscribe from a group we left");
        }
        self.leaves.clear();
        self.fail_changes(ChangeFailure::Closed)
    }
}

#[cfg(test)]
mod tests {
    use openmls::prelude::{BasicCredential, LeafNodeIndex};
    use openmls_traits::OpenMlsProvider as _;
    use openmls_traits::types::SignatureScheme;

    use super::*;
    use crate::conversation::group_v3::external::tests::{leaf_key, provider};
    use crate::inbox_v2::MlsEphemeralPqProvider;
    use crate::service_traits::AuthResult;

    /// Answers the same of every signer.
    #[derive(Debug)]
    struct Says(Result<AuthResult, String>);

    impl AuthService for Says {
        type Error = String;

        fn validate_signer(&self, _: SignerKey, _: ParticipantId) -> Result<AuthResult, String> {
            self.0.clone()
        }

        fn signers_for_participant(&self, _: &ParticipantId) -> Result<Vec<SignerKey>, String> {
            Ok(Vec::new())
        }
    }

    const VALID: Says = Says(Ok(AuthResult::Valid));

    fn member(index: u32, name: &[u8], encryption_key: &[u8], signature_key: Vec<u8>) -> Member {
        Member::new(
            LeafNodeIndex::new(index),
            encryption_key.to_vec(),
            signature_key,
            BasicCredential::new(name.to_vec()).into(),
        )
    }

    /// Raya at leaf 1, and her request.
    fn raya(p: &MlsEphemeralPqProvider) -> (Member, LeaveRequest) {
        let (private, public) = leaf_key(p);
        let member = member(1, b"raya", b"leaf", public.clone());
        let mut request = LeaveRequest {
            signer_key: public.into(),
            leaf: leaf_name(b"leaf"),
            answerer: Bytes::from_static(b"saro"),
            signature: Bytes::new(),
        };
        request.signature = p
            .crypto()
            .sign(
                SignatureScheme::ED25519,
                &request.signed_bytes("convo"),
                &private,
            )
            .unwrap()
            .into();
        (member, request)
    }

    #[test]
    fn a_request_covers_its_signer() {
        let p = provider();
        let (raya, request) = raya(&p);
        let covers =
            |convo: &str, removed: &[Member]| request.covers(p.crypto(), &VALID, convo, removed);
        let other = || member(2, b"pax", b"other", vec![2; 32]);
        assert!(covers("convo", std::slice::from_ref(&raya)));
        assert!(!covers("another", std::slice::from_ref(&raya)));
        assert!(!covers("convo", &[other()]));
        assert!(!covers("convo", &[raya.clone(), other()]));
        assert!(!covers("convo", &[]));

        // She was invited again since, under the same key.
        let back = member(1, b"raya", b"new leaf", raya.signature_key);
        assert!(!covers("convo", &[back]));
    }

    #[test]
    fn a_request_changed_on_the_way_covers_nothing() {
        let p = provider();
        let (raya, request) = raya(&p);
        for change in [
            |r: &mut LeaveRequest| r.answerer = Bytes::from_static(b"pax"),
            |r: &mut LeaveRequest| r.signature = Bytes::new(),
        ] {
            let mut request = request.clone();
            change(&mut request);
            assert!(!request.covers(p.crypto(), &VALID, "convo", std::slice::from_ref(&raya)));
        }
    }

    /// Somebody seated a leaf under Raya's name. It may leave, but not take her along.
    #[test]
    fn only_a_known_installation_speaks_for_the_others() {
        let p = provider();
        let (signer, request) = raya(&p);
        let removed = [signer.clone(), member(3, b"raya", b"phone", vec![3; 32])];
        let covers =
            |auth, removed: &[Member]| request.covers(p.crypto(), &Says(auth), "convo", removed);
        assert!(covers(Ok(AuthResult::Valid), &removed));
        assert!(covers(Err("out of reach".into()), &removed));
        assert!(!covers(Ok(AuthResult::Invalid), &removed));
        assert!(!covers(Ok(AuthResult::Revoked), &removed));
        assert!(covers(Ok(AuthResult::Invalid), &[signer]));
    }

    #[test]
    fn one_member_goes_first_and_one_second() {
        let turns: Vec<_> = (0..9).map(turns_before).collect();
        assert_eq!(turns, [0, 1, 2, 2, 3, 3, 3, 3, 4]);
    }
}
