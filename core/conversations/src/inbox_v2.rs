mod identity;
mod mls_provider;

use crate::conversation::mls_storage::{KeyPackages, MlsAdapter};
use crate::errors::SendError;
use crate::kv::KvTransaction;
use crate::storage::{KvStore, Namespace};
use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use chat_proto::logoschat::envelope::EnvelopeV1;
use de_mls::protos::de_mls::messages::v1::MemberWelcome;
use openmls::prelude::tls_codec::Serialize;
use openmls::prelude::*;
use prost::{Message, Oneof};
use sds::StartPoint;
use tracing::instrument;
use tracing::{debug, info};

pub use identity::MlsIdentityProvider;
pub(crate) use mls_provider::MlsEphemeralPqProvider;

use crate::ChatError;
use crate::DeliveryService;
use crate::RegistrationService;
use crate::conversation::GroupV1Convo;
use crate::conversation::GroupV2Convo;
use crate::conversation::mls_extensions::{GROUP_METADATA_EXTENSION_TYPE, ROLES_PROPOSAL_TYPE};
use crate::conversation::mls_groups::convo_id_for;
use crate::conversation::{GroupConvo, GroupV3Convo};
use crate::outcomes::ConversationClass;
use crate::service_context::{ConvoContext, ExternalServices, ServiceContext};
use crate::utils::{blake2b_hex, hash_size};
use crate::{AddressedEnvelope, IdentityProvider, SignerRef};

pub(crate) const CIPHER_SUITE: Ciphersuite =
    Ciphersuite::MLS_256_XWING_CHACHA20POLY1305_SHA256_Ed25519;

// Define unique Identifiers derivations used in InboxV2
pub(crate) fn delivery_address_for(signer: SignerRef) -> String {
    let id = signer.to_string();
    blake2b_hex::<hash_size::DeliveryAddr>(&["InboxV2|", "delivery_address|", &id])
}

fn conversation_id_for(signer: SignerRef) -> String {
    let id = signer.to_string();
    blake2b_hex::<hash_size::ConvoId>(&["InboxV2|", "conversation_id|", &id])
}

/// A GroupV1 welcome for `signer`, addressed to its InboxV2 1-1 channel.
pub fn create_invite(
    signer: SignerRef,
    welcome: &MlsMessageOut,
) -> Result<AddressedEnvelope, ChatError> {
    let frame = InboxV2Frame {
        payload: Some(InviteType::GroupV1(GroupV1HeavyInvite {
            welcome_bytes: welcome.to_bytes()?,
        })),
    };
    let envelope = EnvelopeV1 {
        conversation_hint: conversation_id_for(signer),
        salt: 0,
        payload: frame.encode_to_vec().into(),
    };
    Ok(AddressedEnvelope {
        delivery_address: delivery_address_for(signer),
        data: envelope.encode_to_vec(),
    })
}

/// Deliver a de-mls welcome to `signer` over its InboxV2 1-1 channel.
/// Mirrors the GroupV1 `create_invite`, but carries a de-mls `MemberWelcome` and publishes it.
pub fn invite_user_v2<DS: DeliveryService>(
    ds: &mut DS,
    signer: SignerRef,
    welcome: &MemberWelcome,
) -> Result<(), ChatError> {
    let frame = InboxV2Frame {
        payload: Some(InviteType::GroupV2(welcome.encode_to_vec())),
    };
    let envelope = EnvelopeV1 {
        conversation_hint: conversation_id_for(signer),
        salt: 0,
        payload: frame.encode_to_vec().into(),
    };
    ds.publish(AddressedEnvelope {
        delivery_address: delivery_address_for(signer),
        data: envelope.encode_to_vec(),
    })
    .map_err(ChatError::generic)
    .map(drop)
}

pub fn create_invite_v3(
    signer: SignerRef,
    welcome: &MlsMessageOut,
    commit: &StartPoint,
) -> Result<AddressedEnvelope, SendError> {
    let frame = InboxV2Frame {
        payload: Some(InviteType::GroupV3(GroupV3Invite {
            welcome_bytes: welcome.to_bytes()?,
            commit_message_id: commit.message_id.clone(),
            commit_lamport_timestamp: commit.lamport_timestamp,
        })),
    };
    let envelope = EnvelopeV1 {
        conversation_hint: conversation_id_for(signer),
        salt: 0,
        payload: frame.encode_to_vec().into(),
    };

    Ok(AddressedEnvelope {
        delivery_address: delivery_address_for(signer),
        data: envelope.encode_to_vec(),
    })
}

/// Under which key a conversation keeps the digest of the Welcome that let us in. An inviter who
/// hasn't heard from us sends it again, which is no error.
const JOINED_BY: &[u8] = b"joined_by";

fn welcome_digest(welcome: &[u8]) -> Vec<u8> {
    Blake2b::<U32>::digest(welcome).to_vec()
}

/// Whether the conversation `cx` is bound to is one this Welcome let us into.
fn joined_by<S: ExternalServices>(
    cx: &mut ConvoContext<'_, S>,
    digest: &[u8],
) -> Result<bool, ChatError> {
    cx.read(|cx| Ok(cx.kv.get(JOINED_BY)?.as_deref() == Some(digest)))
}

fn remember_welcome<S: ExternalServices>(
    cx: &mut ConvoContext<'_, S>,
    digest: &[u8],
) -> Result<(), ChatError> {
    cx.transaction(|cx| Ok(cx.kv.put(JOINED_BY, digest)?))
}

/// A conversation an InboxV2 invite admitted this installation to.
pub(crate) struct Joined<S: ExternalServices> {
    pub(crate) convo: Box<dyn GroupConvo<S>>,
    /// The display class its invite type implies.
    pub(crate) class: ConversationClass,
    /// The namespace its state lives in.
    pub(crate) namespace: Namespace,
    /// Whether it replaces one we hold (a GroupV3 re-add).
    pub(crate) replaces: bool,
}

/// A PQ focused Conversation initializer.
/// InboxV2 is signer-scoped: it receives invites under this installation's
/// signer id (the hex of the signer's verifying key), supporting PQ based
/// conversation protocols such as MLS.
pub struct InboxV2 {
    id: String,
    signer_id: String,
}

impl InboxV2 {
    pub fn new<DS: DeliveryService>(
        ident: &impl IdentityProvider,
        delivery: &mut DS,
    ) -> Result<Self, DS::Error> {
        let signer_key = ident.signer_key();

        // Subscribe to the InboxV2 rendezvous address.
        delivery.subscribe(&delivery_address_for(signer_key))?;

        Ok(Self {
            id: conversation_id_for(signer_key),
            signer_id: signer_key.to_string(),
        })
    }

    /// Submit MlsKeypackage to registration service, once the transaction storing the private keys
    /// it commits to has landed, so the registry never serves a package whose welcome this
    /// installation could not open.
    pub fn register<S: ExternalServices>(
        &self,
        cx: &mut ServiceContext<S>,
        store: &S::CS,
    ) -> Result<(), ChatError> {
        let proposals = vec![ProposalType::Custom(ROLES_PROPOSAL_TYPE)];
        self.register_listing(cx, store, proposals)
    }

    /// [`Self::register`] for a client that knows no roles.
    #[cfg(feature = "test-support")]
    pub fn register_without_roles<S: ExternalServices>(
        &self,
        cx: &mut ServiceContext<S>,
        store: &S::CS,
    ) -> Result<(), ChatError> {
        self.register_listing(cx, store, vec![])
    }

    fn register_listing<S: ExternalServices>(
        &self,
        cx: &mut ServiceContext<S>,
        store: &S::CS,
        proposals: Vec<ProposalType>,
    ) -> Result<(), ChatError> {
        let tx = KvTransaction::begin(store)?;
        let keypackage_bytes = self
            .create_keypackage(cx, &tx, proposals)?
            .tls_serialize_detached()?;
        tx.commit()?;

        // TODO: publishes a single key package per installation. The intended
        // design is a pool of one-time key packages (the registry pops one per
        // fetch, the client replenishes) with the last-resort key package as the
        // exhaustion fallback rather than the primary; that needs pop/claim
        // semantics in the registry service. Tracked in #169.
        cx.registry
            .register(&cx.mls_identity, keypackage_bytes)
            .map_err(ChatError::generic)?;

        Ok(())
    }

    /// Whether `store` holds a key package of this installation's signer.
    pub fn has_key_package(&self, store: &impl KvStore) -> Result<bool, ChatError> {
        let tx = KvTransaction::begin(store)?;
        Ok(self.key_packages(&tx).any()?)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The convo built from an invite, paired with the display class its invite
    /// type implies: `InviteType::GroupV1` carries the pairwise DirectV1 welcome,
    /// so it is `Dm`; `InviteType::GroupV2` is a real group.
    ///
    /// InboxV2 opens a welcome with its key package in a transaction of its own, and the
    /// conversation then joins in one it opens itself.
    ///
    /// `held` names the namespace of a conversation this installation already holds under an id,
    /// so a re-add joins in the scope of the conversation it replaces. `admit` gets the id of the
    /// conversation any other welcome names, and may refuse the join before it writes anything.
    #[instrument(name = "inboxV2.handle_frame", skip_all, fields(user_id = %service_ctx.mls_identity.display_name()))]
    pub fn handle_frame<S: ExternalServices>(
        &self,
        service_ctx: &mut ServiceContext<S>,
        store: &S::CS,
        held: &dyn Fn(&str) -> Option<Namespace>,
        admit: &dyn Fn(&str) -> Result<(), ChatError>,
        payload_bytes: &[u8],
    ) -> Result<Option<Joined<S>>, ChatError> {
        // On a broadcast transport the inbox address also receives traffic
        // that isn't an invite (or that prost decodes into an empty frame).
        // Treat anything we can't interpret as "not for us" and skip it,
        // rather than failing the whole poll cycle.
        let Ok(inbox_frame) = InboxV2Frame::decode(payload_bytes) else {
            return Ok(None);
        };
        let Some(payload) = inbox_frame.payload else {
            return Ok(None);
        };

        match payload {
            InviteType::GroupV1(inv) => {
                let Some(convo) = self.handle_heavy_invite(service_ctx, store, held, admit, inv)?
                else {
                    return Ok(None);
                };
                Ok(Some(Joined {
                    convo: Box::new(convo),
                    class: ConversationClass::Dm,
                    namespace: Namespace::new(GroupV1Convo::TYPE_NAME),
                    replaces: false,
                }))
            }
            InviteType::GroupV2(welcome_bytes) => {
                info!("Process WelcomeMessage");
                let mw =
                    MemberWelcome::decode(welcome_bytes.as_slice()).map_err(ChatError::generic)?;
                let convo = self.with_key_packages(store, |key_packages| {
                    GroupV2Convo::new_from_welcome(service_ctx, key_packages, &mw)
                })?;
                admit(convo.id())?;
                Ok(Some(Joined {
                    convo: Box::new(convo),
                    class: ConversationClass::Group,
                    namespace: Namespace::new(GroupV2Convo::TYPE_NAME),
                    replaces: false,
                }))
            }
            InviteType::GroupV3(invite) => {
                info!("Process V3 WelcomeMessage");
                let welcome = Self::parse_heavy_welcome(&invite.welcome_bytes)?;
                let start = StartPoint {
                    message_id: invite.commit_message_id,
                    lamport_timestamp: invite.commit_lamport_timestamp,
                };
                let processed = self.with_key_packages(store, |key_packages| {
                    GroupV3Convo::process_welcome(service_ctx, key_packages, welcome)
                })?;
                let convo_id = convo_id_for(processed.unverified_group_info().group_id());
                // A conversation core holds keeps its namespace, and the welcome must replace it.
                let held = held(&convo_id);
                let digest = welcome_digest(&invite.welcome_bytes);
                if let Some(namespace) = held
                    && joined_by(
                        &mut service_ctx.for_convo(store, namespace, &convo_id),
                        &digest,
                    )?
                {
                    debug!(convo = %convo_id, "ignoring a repeated invitation");
                    return Ok(None);
                }
                let replaces = held.is_some();
                let namespace = held.unwrap_or(Namespace::new(GroupV3Convo::TYPE_NAME));
                let mut cx = service_ctx.for_convo(store, namespace, &convo_id);
                // A replaced conversation keeps its record.
                if !replaces {
                    admit(&convo_id)?;
                    cx = cx.recording(GroupV3Convo::TYPE_NAME);
                }
                let convo = GroupV3Convo::new_from_welcome(&mut cx, processed, start, replaces)?;
                remember_welcome(&mut cx, &digest)?;
                let class = if convo.is_direct() {
                    ConversationClass::Dm
                } else {
                    ConversationClass::Group
                };
                Ok(Some(Joined {
                    convo: Box::new(convo),
                    class,
                    namespace,
                    replaces,
                }))
            }
        }
    }

    /// The key packages of this installation's signer.
    fn key_packages<'a>(&'a self, tx: &'a KvTransaction<'_>) -> KeyPackages<'a> {
        KeyPackages::for_signer(tx, &self.signer_id)
    }

    /// Runs `op` on this installation's key packages, in a transaction of InboxV2's own.
    fn with_key_packages<T>(
        &self,
        store: &impl KvStore,
        op: impl FnOnce(KeyPackages<'_>) -> Result<T, ChatError>,
    ) -> Result<T, ChatError> {
        let tx = KvTransaction::begin(store)?;
        let value = op(self.key_packages(&tx))?;
        tx.commit()?;
        Ok(value)
    }

    fn handle_heavy_invite<S: ExternalServices>(
        &self,
        cx: &mut ServiceContext<S>,
        store: &S::CS,
        held: &dyn Fn(&str) -> Option<Namespace>,
        admit: &dyn Fn(&str) -> Result<(), ChatError>,
        invite: GroupV1HeavyInvite,
    ) -> Result<Option<GroupV1Convo>, ChatError> {
        let (msg_in, _rest) = MlsMessageIn::tls_deserialize_bytes(invite.welcome_bytes.as_slice())?;

        let MlsMessageBodyIn::Welcome(welcome) = msg_in.extract() else {
            return Err(ChatError::ProtocolExpectation(
                "something else",
                "Welcome".into(),
            ));
        };

        let processed = self.with_key_packages(store, |key_packages| {
            GroupV1Convo::process_welcome(cx, key_packages, welcome)
        })?;
        let convo_id = convo_id_for(processed.unverified_group_info().group_id());
        let digest = welcome_digest(&invite.welcome_bytes);
        if let Some(namespace) = held(&convo_id)
            && joined_by(&mut cx.for_convo(store, namespace, &convo_id), &digest)?
        {
            debug!(convo = %convo_id, "ignoring a repeated invitation");
            return Ok(None);
        }
        admit(&convo_id)?;
        let namespace = Namespace::new(GroupV1Convo::TYPE_NAME);
        let mut cx = cx
            .for_convo(store, namespace, &convo_id)
            .recording(GroupV1Convo::TYPE_NAME);
        let convo = GroupV1Convo::new_from_welcome(&mut cx, processed)?;
        remember_welcome(&mut cx, &digest)?;
        Ok(Some(convo))
    }

    pub(crate) fn parse_heavy_welcome(welcome_bytes: &[u8]) -> Result<Welcome, ChatError> {
        let (msg_in, _rest) = MlsMessageIn::tls_deserialize_bytes(welcome_bytes)?;

        let MlsMessageBodyIn::Welcome(welcome) = msg_in.extract() else {
            return Err(ChatError::ProtocolExpectation(
                "something else",
                "Welcome".into(),
            ));
        };

        Ok(welcome)
    }

    fn create_keypackage<S: ExternalServices>(
        &self,
        cx: &ServiceContext<S>,
        tx: &KvTransaction<'_>,
        proposals: Vec<ProposalType>,
    ) -> Result<KeyPackage, ChatError> {
        // Last-resort key package. openmls consumes (deletes) a normal key
        // package's init key on the first welcome that uses it; since each
        // installation publishes just one, a second group inviting it would find
        // no matching key package and reject the welcome ("welcome not addressed
        // to this member"). Last-resort key packages are retained, so one admits
        // the installation to any number of groups. Every key-package extension
        // must be advertised in the leaf capabilities, hence LastResort there.
        let capabilities = Capabilities::builder()
            .ciphersuites(vec![CIPHER_SUITE])
            .extensions(vec![
                ExtensionType::ApplicationId,
                ExtensionType::LastResort,
                ExtensionType::Unknown(GROUP_METADATA_EXTENSION_TYPE),
            ])
            .proposals(proposals)
            .build();
        let a = KeyPackage::builder()
            .mark_as_last_resort()
            .leaf_node_capabilities(capabilities)
            .build(
                CIPHER_SUITE,
                &cx.mls(MlsAdapter::KeyPackages(self.key_packages(tx))),
                &cx.mls_identity,
                cx.mls_identity.get_credential(),
            )
            .map_err(ChatError::generic)?;

        Ok(a.key_package().clone())
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct InboxV2Frame {
    #[prost(oneof = "InviteType", tags = "1, 2, 3")]
    pub payload: Option<InviteType>,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum InviteType {
    #[prost(message, tag = "1")]
    GroupV1(GroupV1HeavyInvite),
    #[prost(bytes, tag = "2")]
    GroupV2(Vec<u8>),
    #[prost(message, tag = "3")]
    GroupV3(GroupV3Invite),
}

#[derive(Clone, PartialEq, Message)]
pub struct GroupV1HeavyInvite {
    #[prost(bytes, tag = "1")]
    pub welcome_bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GroupV3Invite {
    #[prost(bytes, tag = "1")]
    pub welcome_bytes: Vec<u8>,
    /// The SDS id and Lamport timestamp of the commit that adds the joiner, whose channel starts
    /// there.
    #[prost(string, tag = "2")]
    pub commit_message_id: String,
    #[prost(uint64, tag = "3")]
    pub commit_lamport_timestamp: u64,
}
