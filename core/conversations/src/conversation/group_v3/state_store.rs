//! What a GroupV3 group keeps outside OpenMLS and its SDS channel, in the group's scope as JSON
//! under `state`.

use std::collections::{BTreeMap, VecDeque};

use openmls::framing::{PrivateMessageIn, ProtocolMessage, PublicMessageIn};
use openmls::group::MlsGroup;
use openmls::prelude::tls_codec::{DeserializeBytes as _, Serialize as _};
use serde::{Deserialize, Serialize};

use crate::SignerKey;
use crate::conversation::mls_utils::EpochFingerprint;
use crate::conversation::{ConvoStatus, MessageId};
use crate::kv::ScopedKvStore;
use crate::service_context::ServiceContext;
use crate::{ChatError, ExternalServices, GroupChange, IdentityProvider as _};

use super::additions::{StoredAdditions, WantedAdditions};
use super::beacons::{Beacons, StoredBeacons};
use super::commits::DeferredCommit;
use super::debug_data::DebugState;
use super::devices::Devices;
use super::finality::{StoredTimeout, Timeout};
use super::invitations::Invitations;
use super::leave::{HeardLeave, Leaving};
use super::past_epochs::PastEpochs;
use super::removals::{Revocations, StoredRemovals, WantedRemovals};
use super::sds_channel::SdsChannel;
use super::state::Gv3States;
use super::sync_state::{GroupSyncState, StoredSyncState};
use super::{COMMIT_FINALIZE_TIMEOUT, GroupV3Convo, GroupV3ConvoData};

const STATE_KEY: &[u8] = b"state";

/// The group's state as [`store`] writes it.
#[derive(Serialize)]
struct StateOut<'a> {
    state: &'a Gv3States,
    deferred_commits: Vec<(&'a EpochFingerprint, &'a DeferredCommit)>,
    finality: StoredTimeout,
    beacons: StoredBeacons,
    readds: &'a VecDeque<(Vec<u8>, u64)>,
    readd_attempt: u32,
    sync: StoredSyncState,
    later_epoch_msgs: Vec<(&'a MessageId, StoredMlsMessage)>,
    peer_epochs: Vec<(Vec<u8>, BTreeMap<u64, String>)>,
    past_epochs: &'a PastEpochs,
    invitations: &'a Invitations,
    changes: &'a [GroupChange],
    refused: &'a VecDeque<(Vec<u8>, u64)>,
    leaving: Option<&'a Leaving>,
    leaves: &'a [HeardLeave],
    wanted_removals: StoredRemovals,
    removed_participants: StoredRemovals,
    additions: StoredAdditions,
}

/// The group's state as [`load`] reads it back.
#[derive(Deserialize)]
struct StateIn {
    state: Gv3States,
    deferred_commits: Vec<(EpochFingerprint, DeferredCommit)>,
    finality: StoredTimeout,
    beacons: StoredBeacons,
    readds: VecDeque<(Vec<u8>, u64)>,
    readd_attempt: u32,
    sync: StoredSyncState,
    later_epoch_msgs: Vec<(MessageId, StoredMlsMessage)>,
    peer_epochs: Vec<(Vec<u8>, BTreeMap<u64, String>)>,
    // Missing in what an earlier version stored.
    #[serde(default)]
    past_epochs: PastEpochs,
    #[serde(default)]
    invitations: Invitations,
    // What a store written before these existed leaves empty.
    #[serde(default)]
    changes: Vec<GroupChange>,
    #[serde(default)]
    refused: VecDeque<(Vec<u8>, u64)>,
    #[serde(default)]
    leaving: Option<Leaving>,
    #[serde(default)]
    leaves: Vec<HeardLeave>,
    /// Missing in what was stored before removals were remembered.
    #[serde(default)]
    wanted_removals: StoredRemovals,
    #[serde(default)]
    removed_participants: StoredRemovals,
    #[serde(default)]
    additions: StoredAdditions,
}

/// An MLS message as it travels, without the framing that names its kind.
#[derive(Serialize, Deserialize)]
enum StoredMlsMessage {
    Public(Vec<u8>),
    Private(Vec<u8>),
}

/// Writes `group`'s state into `kv`.
pub(super) fn store(kv: ScopedKvStore<'_>, group: &GroupV3Convo) -> Result<(), ChatError> {
    let GroupV3Convo { data, state } = group;
    let state = StateOut {
        state,
        deferred_commits: data.deferred_commits.iter().collect(),
        finality: data.finality.stored(),
        beacons: data.beacons.stored(),
        readds: &data.readds,
        readd_attempt: data.readd_attempt,
        sync: data.sync.stored(),
        later_epoch_msgs: data
            .later_epoch_msgs
            .iter()
            .map(|(message_id, message)| Ok((message_id, message.try_into()?)))
            .collect::<Result<_, ChatError>>()?,
        peer_epochs: data.debug_data.stored(),
        past_epochs: &data.past_epochs,
        invitations: &data.invitations,
        changes: &data.changes,
        refused: &data.refused,
        leaving: data.leaving.as_ref(),
        leaves: &data.leaves,
        wanted_removals: data.wanted_removals.stored_signers(),
        removed_participants: data.wanted_removals.stored_participants(),
        additions: data.additions.stored(),
    };
    let bytes = serde_json::to_vec(&state).map_err(ChatError::generic)?;
    Ok(kv.put(STATE_KEY, &bytes)?)
}

/// What a group that replaces another has to know of it.
#[derive(Default, Deserialize)]
pub(super) struct Replaced {
    /// The changes it was still to make.
    #[serde(default)]
    pub changes: Vec<GroupChange>,
    #[serde(default)]
    leaving: Option<Leaving>,
    #[serde(default)]
    wanted_removals: StoredRemovals,
    #[serde(default)]
    removed_participants: StoredRemovals,
    #[serde(default)]
    additions: StoredAdditions,
    sync: Option<StoredSyncState>,
}

impl Replaced {
    /// Reads the group [`store`] last wrote into `kv`.
    pub(super) fn read(kv: ScopedKvStore<'_>) -> Result<Self, ChatError> {
        let Some(bytes) = kv.get(STATE_KEY)? else {
            return Ok(Self::default());
        };
        serde_json::from_slice(&bytes).map_err(ChatError::generic)
    }

    pub(super) fn has_left(&self) -> bool {
        self.leaving.is_some()
    }

    /// The removals and the additions it asked for, as far as they still have to happen on the
    /// branch we move to. `own` and `members` were in it.
    pub(super) fn wanted(
        &self,
        own: &SignerKey,
        members: &[SignerKey],
    ) -> (WantedRemovals, WantedAdditions) {
        let sync = self.sync.clone();
        let shared = sync
            .and_then(|sync| GroupSyncState::restore(own.clone(), sync).last_shared_epoch(members));
        (
            WantedRemovals::restore(
                self.wanted_removals.clone(),
                self.removed_participants.clone(),
            ),
            WantedAdditions::restore(self.additions.clone()).carried_over(shared),
        )
    }
}

/// Rebuilds the group [`store`] last wrote into `kv`, around its MLS group and its SDS channel.
/// Our beacon is made again, due at once. The app hears the group's status again, unless the
/// group is paused.
pub(super) fn load<S: ExternalServices>(
    cx: &ServiceContext<S>,
    kv: ScopedKvStore<'_>,
    mls_group: MlsGroup,
    channel: SdsChannel,
) -> Result<GroupV3Convo, ChatError> {
    let bytes = kv
        .get(STATE_KEY)?
        .ok_or_else(|| ChatError::NoConvo("no GroupV3 state in the group's scope".into()))?;
    let state: StateIn = serde_json::from_slice(&bytes).map_err(ChatError::generic)?;
    let convo_id = hex::encode(mls_group.group_id().as_slice());
    let later_epoch_msgs = state
        .later_epoch_msgs
        .into_iter()
        .map(|(message_id, message)| Ok((message_id, message.try_into()?)))
        .collect::<Result<_, ChatError>>()?;
    let data = GroupV3ConvoData {
        beacons: Beacons::restore(cx, state.beacons, &mls_group, &convo_id),
        convo_id,
        mls_group,
        channel,
        outbox: Vec::new(),
        deferred_commits: state.deferred_commits.into_iter().collect(),
        finality: Timeout::restore(COMMIT_FINALIZE_TIMEOUT, state.finality),
        readds: state.readds,
        readd_attempt: state.readd_attempt,
        sync: GroupSyncState::restore(cx.mls_identity.signer_key().clone(), state.sync),
        reported_status: ConvoStatus::Paused,
        later_epoch_msgs,
        debug_data: DebugState::restore(state.peer_epochs),
        past_epochs: state.past_epochs,
        invitations: state.invitations,
        self_repair: Default::default(),
        changes: state.changes,
        refused: state.refused,
        leaving: state.leaving,
        leaves: state.leaves,
        #[cfg(feature = "test-support")]
        ignores_roles: false,
        wanted_removals: WantedRemovals::restore(state.wanted_removals, state.removed_participants),
        additions: WantedAdditions::restore(state.additions),
        revocations: Revocations::default(),
        devices: Devices::default(),
    };
    Ok(GroupV3Convo {
        data,
        state: state.state,
    })
}

impl TryFrom<&ProtocolMessage> for StoredMlsMessage {
    type Error = ChatError;

    fn try_from(message: &ProtocolMessage) -> Result<Self, Self::Error> {
        Ok(match message {
            ProtocolMessage::PublicMessage(message) => Self::Public(
                message
                    .tls_serialize_detached()
                    .map_err(ChatError::generic)?,
            ),
            ProtocolMessage::PrivateMessage(message) => Self::Private(
                message
                    .tls_serialize_detached()
                    .map_err(ChatError::generic)?,
            ),
        })
    }
}

impl TryFrom<StoredMlsMessage> for ProtocolMessage {
    type Error = ChatError;

    fn try_from(stored: StoredMlsMessage) -> Result<Self, Self::Error> {
        Ok(match stored {
            StoredMlsMessage::Public(bytes) => PublicMessageIn::tls_deserialize_exact_bytes(&bytes)
                .map_err(ChatError::generic)?
                .into(),
            StoredMlsMessage::Private(bytes) => {
                PrivateMessageIn::tls_deserialize_exact_bytes(&bytes)
                    .map_err(ChatError::generic)?
                    .into()
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use openmls::prelude::{
        BasicCredential, CredentialWithKey, MIXED_PLAINTEXT_WIRE_FORMAT_POLICY,
        MlsGroupCreateConfig, MlsMessageIn, MlsMessageOut,
    };
    use openmls_traits::OpenMlsProvider as _;
    use openmls_traits::crypto::OpenMlsCrypto as _;
    use openmls_traits::signatures::{Signer, SignerError};
    use openmls_traits::types::SignatureScheme;

    use super::*;
    use crate::conversation::group_v3::external::tests::{leaf_key, provider};
    use crate::inbox_v2::{CIPHER_SUITE, MlsEphemeralPqProvider};

    struct Leaf {
        p: MlsEphemeralPqProvider,
        private: Vec<u8>,
    }

    impl Signer for Leaf {
        fn sign(&self, payload: &[u8]) -> Result<Vec<u8>, SignerError> {
            self.p
                .crypto()
                .sign(SignatureScheme::ED25519, payload, &self.private)
                .map_err(|_| SignerError::SigningError)
        }

        fn signature_scheme(&self) -> SignatureScheme {
            SignatureScheme::ED25519
        }
    }

    fn received(message: MlsMessageOut) -> ProtocolMessage {
        MlsMessageIn::tls_deserialize_exact_bytes(&message.to_bytes().unwrap())
            .unwrap()
            .try_into_protocol_message()
            .unwrap()
    }

    fn read_back(message: &ProtocolMessage) -> ProtocolMessage {
        let bytes = serde_json::to_vec(&StoredMlsMessage::try_from(message).unwrap()).unwrap();
        serde_json::from_slice::<StoredMlsMessage>(&bytes)
            .unwrap()
            .try_into()
            .unwrap()
    }

    /// Messages held for a later epoch read back as they arrived: content in a private message,
    /// and here a commit in a public one.
    #[test]
    fn a_held_message_reads_back_as_it_arrived() {
        let p = provider();
        let (private, public) = leaf_key(&p);
        let leaf = Leaf { p, private };
        let credential = CredentialWithKey {
            credential: BasicCredential::new(public.clone()).into(),
            signature_key: public.into(),
        };
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(CIPHER_SUITE)
            .wire_format_policy(MIXED_PLAINTEXT_WIRE_FORMAT_POLICY)
            .build();
        let mut group = MlsGroup::new(&leaf.p, &leaf, &config, credential).unwrap();
        let content = received(group.create_message(&leaf.p, &leaf, b"held").unwrap());
        let (commit, ..) = group.commit_to_pending_proposals(&leaf.p, &leaf).unwrap();
        let commit = received(commit);

        match (&content, read_back(&content)) {
            (ProtocolMessage::PrivateMessage(sent), ProtocolMessage::PrivateMessage(back)) => {
                assert_eq!(sent, &back)
            }
            _ => panic!("content travels in a private message"),
        }
        match (&commit, read_back(&commit)) {
            (ProtocolMessage::PublicMessage(sent), ProtocolMessage::PublicMessage(back)) => {
                assert_eq!(sent, &back)
            }
            _ => panic!("this group sends its commits in public messages"),
        }
    }
}
