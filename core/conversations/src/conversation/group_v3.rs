// TESTING ONLY
// A Group Conversation that uses SDS for message ordering
//
// Invariants:
//  - Signers are not allowed change their SigningKey.
//  - A member commits only what its participant's role allows, see `roles`.
//

mod additions;
mod beacons;
mod changes;
mod commits;
mod debug_data;
mod debug_events;
mod devices;
mod external;
mod finality;
mod handlers;
#[cfg(any(test, feature = "test-support"))]
pub mod inspect;
mod invitations;
mod leave;
mod past_epochs;
mod payloads;
mod readd;
mod removals;
mod roles;
mod sds_channel;
mod sds_fs;
mod sds_store;
mod sealed;
mod send;
mod state;
mod state_store;
mod sync_state;
mod trace;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use openmls::ciphersuite::hash_ref::ProposalRef;
use openmls::framing::ProtocolMessage;
use openmls::group::{JoinBuilder, MlsGroup, ProcessedWelcome, StagedWelcome};
use openmls::key_packages::KeyPackage;
use openmls::messages::Welcome;
use openmls::prelude::GroupId;
use openmls_traits::storage::StorageProvider as _;
use prost::Message as _;
use sds::StartPoint;
use tracing::field::{Empty, display};
use tracing::{Span, debug, info, instrument, warn};

use crate::AddressedEnvelope;
use crate::conversation::group_v3::state::Gv3States;
use crate::conversation::mls_extensions::ConvoMetaInfo;
use crate::conversation::mls_groups::{self, create_group, group_join_config};
use crate::conversation::mls_storage::{KeyPackages, MlsAdapter};
use crate::conversation::mls_trace::record::{ConvoId, Short};
use crate::conversation::mls_utils::EpochFingerprint;
use crate::conversation::{
    ConversationId, ConversationIdRef, Convo, ConvoBase, ConvoStatus, Debuggable, GroupConvo,
    HasStatus, Identified, PayloadTag, Typed,
};
use crate::kv::ScopedKvStore;
use crate::service_context::{ConvoContext, ReAddTarget, ServiceContext, TxContext};
use crate::utils::{blake2b_hex, hash_size};
use crate::{
    ChatError, ConvoMetadata, ConvoOutcome, DebugData, DeliveryInfo, DeliveryService,
    ExternalServices, GroupChange, GroupRoles, IdentityProvider, Observation, Signer, SignerKey,
    WakeupService,
};

use super::mls_utils::{fetch_key_packages, member_diff, unique};

use self::additions::WantedAdditions;
use self::beacons::Beacons;
use self::commits::DeferredCommit;
use self::debug_data::DebugState;
use self::devices::Devices;
use self::invitations::Invitations;
use self::leave::{HeardLeave, Leaving};
use self::past_epochs::PastEpochs;
use self::payloads::EncryptedSdsMessage;
use self::removals::{Revocations, WantedRemovals};
use self::roles::Changes;
use self::sds_channel::{MAX_GROUP_ID_LEN, SDS_TICK_INTERVAL, SdsChannel};
use self::sds_fs::{ReliabilityKeys, WelcomeKeys};
use self::send::Outgoing;
use self::state_store::Replaced;
use self::sync_state::{GroupSyncState, SyncStatus};

// Type Aliases
type Frame = payloads::GroupV3Frame;

// How long this member waits, from the first commit it defers, sent or received, before it
// finalizes one. The `test-fast-commits` feature puts it under one SDS tick, so a commit lands
// on the next tick.
#[cfg(not(feature = "test-fast-commits"))]
const COMMIT_FINALIZE_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(feature = "test-fast-commits")]
const COMMIT_FINALIZE_TIMEOUT: Duration = Duration::from_millis(100);
// Max messages deferred for a later epoch. Copy value from SDS's incoming buffer.
// TODO: Derive the value from SDS library or based on storage size.
const MAX_LATER_EPOCH_MSGS: usize = 500;

fn delivery_address_from_id(convo_id: &str) -> String {
    blake2b_hex::<hash_size::DeliveryAddr>(&["delivery_addr|", convo_id])
}

/// Payloads sent under the recovery convo id.
const RECOVERY: PayloadTag = PayloadTag(1);

/// Derived from the convo id alone: a forked member holds no epoch secrets.
fn recovery_convo_id(convo_id: &str) -> String {
    blake2b_hex::<hash_size::RecoveryConvoId>(&["recovery_convo_id|", convo_id])
}

pub struct GroupV3Convo {
    data: GroupV3ConvoData,
    state: Gv3States,
}

impl GroupV3Convo {
    // `convo` is recorded on the span once the group exists.
    #[instrument(name = "groupv3.new", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = Empty))]
    pub fn new<S: ExternalServices>(
        cx: &mut ConvoContext<'_, S>,
        info: &ConvoMetaInfo,
        signers: &[SignerKey],
    ) -> Result<Self, ChatError> {
        let mut convo = cx.transaction(|cx| {
            let mut data = GroupV3ConvoData::initialize_group(cx, info)?;
            data.add_founding_signers(cx, signers)?;
            let state = Gv3States::initial(&mut data);
            let mut convo = Self { data, state };
            convo.store(cx.kv)?;
            Ok(convo)
        })?;
        convo.data.publish_queued(cx.services);
        Ok(convo)
    }

    /// Decrypts a Welcome far enough to name the group it admits us to. Only key packages are
    /// read, so the scope the group lands in can be bound from the id this returns.
    pub fn process_welcome<S: ExternalServices>(
        cx: &ServiceContext<S>,
        key_packages: KeyPackages<'_>,
        welcome: Welcome,
    ) -> Result<ProcessedWelcome, ChatError> {
        ProcessedWelcome::new_from_welcome(
            &cx.mls(MlsAdapter::KeyPackages(key_packages)),
            &group_join_config(),
            welcome,
        )
        .map_err(ChatError::generic)
    }

    /// Joins the group a processed Welcome names, starting our SDS channel at `start`, the commit
    /// that added us. With `replace`, the Welcome must replace the group the scope holds: one we
    /// were removed from, or one a re-add we asked for answers. Any other join starts from an empty
    /// scope, so state no conversation lists, such as a group a restart left behind, can't pass for
    /// a group the join replaces.
    #[instrument(name = "groupv3.new_from_welcome", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = Empty))]
    pub fn new_from_welcome<S: ExternalServices>(
        cx: &mut ConvoContext<'_, S>,
        processed: ProcessedWelcome,
        start: StartPoint,
        replace: bool,
    ) -> Result<Self, ChatError> {
        let mut convo = cx.transaction(|cx| {
            if !replace {
                cx.kv.clear()?;
            }
            let provider = cx.mls();
            let join = JoinBuilder::new(&provider, processed);
            // Read before `build` consumes the builder. Unverified until `build` succeeds, and
            // `for_joiner` checks the epoch against the built group.
            let group_info = join.processed_welcome().unverified_group_info();
            // A longer one would make every encrypted header too big to send.
            let group_id_len = group_info.group_id().as_slice().len();
            if group_id_len > MAX_GROUP_ID_LEN {
                return Err(ChatError::generic(format!(
                    "group id of {group_id_len} bytes, longer than {MAX_GROUP_ID_LEN}"
                )));
            }
            let carried =
                WelcomeKeys::from_group_info(group_info.extensions(), group_info.epoch().as_u64())
                    .map_err(ChatError::generic)?;
            let staged = join
                .replace_old_group()
                .build()
                .map_err(ChatError::generic)?;
            let held = held_group_to_replace(cx, &staged)?;
            if replace && held.is_none() {
                return Err(ChatError::generic(
                    "a Welcome for a conversation we hold, with no group to replace",
                ));
            }
            let mls_group = staged.into_group(&provider).map_err(ChatError::generic)?;
            let keys = ReliabilityKeys::for_joiner(&mls_group, &cx.services.crypto, carried)
                .map_err(ChatError::generic)?;

            let mut data = GroupV3ConvoData::from_group(cx.services, mls_group, Some(start), keys)?;
            Span::current().record("convo", display(ConvoId(&data.convo_id)));
            trace::epoch(&data);

            // A replaced group's subscription and tick carry over, unless we left it and it ended
            // both.
            let address = delivery_address_from_id(&data.convo_id);
            if held.is_none() || !cx.services.ds.is_subscribed(&address) {
                data.init(cx.services)?;
            }
            if let Some(held) = &held {
                forget_held_group(cx.kv, held, &data.mls_group)?;
                let replaced = Replaced::read(cx.kv)?;
                // Keep the removals and additions we asked for if a fork is why the group is
                // replaced: the branch we join may lack them. Invited back after a removal, we
                // start afresh.
                if held.is_active() {
                    let members: Vec<_> = held
                        .members()
                        .map(|member| SignerKey::from(member.signature_key.as_slice()))
                        .collect();
                    let own = cx.services.mls_identity.signer_key();
                    (data.wanted_removals, data.additions) = replaced.wanted(own, &members);
                }
                data.changes = replaced.changes;
                cx.services.readd_pending.remove(&data.convo_id);
                info!(convo = %data.convo_id, "a Welcome replaced a group we held");
            }
            data.enter_epoch(cx.services);
            let state = Gv3States::initial(&mut data);
            let mut convo = Self { data, state };
            convo.store(cx.kv)?;
            Ok(convo)
        })?;
        // The join queued its beacon.
        convo.data.publish_queued(cx.services);
        Ok(convo)
    }

    /// Rebuilds the group from its scope, as its last transaction left it. Subscribes to nothing
    /// and arms no tick: a group reloaded in this process keeps both, and core starts one it opens
    /// with [`Self::resume`].
    pub fn load<S: ExternalServices>(cx: &mut ConvoContext<'_, S>) -> Result<Self, ChatError> {
        cx.read(|cx| {
            let convo_id = cx.convo_id().to_string();
            let group_id =
                GroupId::from_slice(&hex::decode(&convo_id).map_err(ChatError::generic)?);
            let mls_group = MlsGroup::load(&MlsAdapter::Convo(cx.kv), &group_id)
                .map_err(ChatError::generic)?
                .ok_or_else(|| ChatError::NoConvo(convo_id.clone()))?;
            let channel = SdsChannel::load(cx.services, cx.kv, &convo_id)?;
            state_store::load(cx.services, cx.kv, mls_group, channel)
        })
    }

    /// Starts a group loaded after a restart: subscribes to its address, arms its tick, and starts
    /// over the waits that ran while we were closed. A group we are out of only gets the one tick
    /// that tells the app so.
    pub(crate) fn resume<S: ExternalServices>(
        &mut self,
        cx: &mut ServiceContext<S>,
    ) -> Result<(), ChatError> {
        if self.data.is_out() {
            cx.wakeup_service
                .wakeup_in(SDS_TICK_INTERVAL, self.data.convo_id.clone());
            return Ok(());
        }
        self.data.finality.start_over();
        self.data.restart_leave_waits(cx.clock.now());
        self.data.init(cx)
    }

    /// Whether the group is what a DirectV2 invites its peer to: two participants under
    /// [`DIRECT_NAME`], without roles. Only a display hint, as any group of two can take that name.
    pub(crate) fn is_direct(&self) -> bool {
        self.data.is_direct()
    }

    /// The tick that ends a group we are out of: no other follows it.
    fn close_down<S: ExternalServices>(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
    ) -> Result<ConvoOutcome, ChatError> {
        self.transaction(cx, |convo, cx| {
            let mut outcome = ConvoOutcome {
                observations: convo.data.close_down(cx.services),
                ..convo.data.default_outcome()
            };
            convo.data.report_status(&mut outcome);
            Ok(outcome)
        })
    }

    /// Writes what the group keeps outside OpenMLS into its scope. Every transaction ends with it,
    /// so the scope holds the group as the transaction left it.
    fn store(&mut self, kv: ScopedKvStore<'_>) -> Result<(), ChatError> {
        self.data.channel.store(kv)?;
        state_store::store(kv, self)
    }

    /// Runs `op` on the group in a transaction that ends with its state stored, then publishes the
    /// frames `op` queued. A failed `op` lands nothing and publishes nothing.
    fn transaction<S: ExternalServices, T>(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        op: impl FnOnce(&mut Self, &mut TxContext<'_, S>) -> Result<T, ChatError>,
    ) -> Result<T, ChatError> {
        let landed = cx.transaction(|cx| {
            let value = op(self, cx)?;
            self.state.close_if_over(&mut self.data);
            self.store(cx.kv)?;
            Ok(value)
        });
        self.data.publish_landed(cx.services, landed)
    }
}

// `sds::Channel` implements no `Debug`.
impl fmt::Debug for GroupV3Convo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupV3Convo")
            .field("convo_id", &self.data.convo_id)
            .field("mls_group", &self.data.mls_group)
            .finish_non_exhaustive()
    }
}

/// Internal data for the GroupV3Convo type.
struct GroupV3ConvoData {
    convo_id: String,
    mls_group: MlsGroup,
    channel: SdsChannel,
    /// Frames the open transaction produced, published once it lands. Empty between operations.
    outbox: Vec<Outgoing>,
    deferred_commits: HashMap<EpochFingerprint, DeferredCommit>,
    finality: finality::Timeout,
    beacons: Beacons,
    /// Signers re-added in a commit we merged, with the epoch it started. Kept
    /// by every member, so a later request can't remove the fresh leaf.
    readds: VecDeque<(Vec<u8>, u64)>,
    /// Our last re-add request's attempt; it picks the answerer.
    readd_attempt: u32,
    sync: GroupSyncState,
    /// The status last reported to the app.
    reported_status: ConvoStatus,
    later_epoch_msgs: Vec<(super::MessageId, ProtocolMessage)>,
    debug_data: DebugState,
    past_epochs: PastEpochs,
    invitations: Invitations,
    self_repair: readd::SelfRepair,
    /// Changes to the group's details asked for here and not yet made, oldest first.
    changes: Vec<GroupChange>,
    /// Who made a commit we refused, and the epoch they left the group at, oldest first.
    refused: VecDeque<(Vec<u8>, u64)>,
    /// Set once we left.
    leaving: Option<Leaving>,
    /// Members who left and are still to be removed.
    leaves: Vec<HeardLeave>,
    /// Commits what the roles forbid, as an altered client could.
    #[cfg(feature = "test-support")]
    ignores_roles: bool,
    /// Removals we asked for.
    wanted_removals: WantedRemovals,
    /// Additions we asked for.
    additions: WantedAdditions,
    revocations: Revocations,
    devices: Devices,
}

impl GroupV3ConvoData {
    fn initialize_group<S: ExternalServices>(
        cx: &mut TxContext<'_, S>,
        info: &ConvoMetaInfo,
    ) -> Result<Self, ChatError> {
        // Create MlsGroup
        let mls_group = create_group(cx, info)?;
        let keys = ReliabilityKeys::genesis(&mls_group, &cx.services.crypto)
            .map_err(ChatError::generic)?;
        let convo = Self::from_group(cx.services, mls_group, None, keys)?;
        Span::current().record("convo", display(ConvoId(&convo.convo_id)));
        trace::epoch(&convo);

        convo.init(cx.services)?;
        Ok(convo)
    }

    /// Adds `signers` to a group without deferring the commit.
    /// This is used during startup to initialize the ratchet tree without waiting for consensus.
    fn add_founding_signers<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        signers: &[SignerKey],
    ) -> Result<(), ChatError> {
        if self.mls_group.members().count() != 1 || self.mls_group.pending_commit().is_some() {
            return Err(ChatError::generic("founding signers need a group of one"));
        }
        let Some(invites) = self.stage_add(cx, signers)? else {
            return Ok(());
        };
        let fingerprint = self
            .mls_group
            .pending_commit()
            .and_then(EpochFingerprint::from_staged_commit)
            .ok_or_else(|| ChatError::generic("no pending commit"))?;

        // Skip `defer_commit` and add the commit directly
        // use the `finalize_deferred_commit` to maintain logging and extra handling.
        self.deferred_commits
            .insert(fingerprint.clone(), DeferredCommit::Pending(invites));
        self.finalize_deferred_commit(cx, &fingerprint)?;
        Ok(())
    }

    /// Stages an add of `signers` and sends its commit. Returns the invites to send once the
    /// commit is merged, or `None` when no one is new.
    fn stage_add<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        signers: &[SignerKey],
    ) -> Result<Option<Vec<AddressedEnvelope>>, ChatError> {
        // filter for duplicates and existing signers
        let existing = mls_groups::signers(&self.mls_group)?.into_iter();
        let signers = unique(member_diff(signers, existing));

        let key_packages: Vec<KeyPackage> = fetch_key_packages(cx.services, signers)?;
        if key_packages.is_empty() {
            warn!("no members to add to mls::group, ignoring");
            return Ok(None);
        }

        let (details, proof) = match self.authorize_add(&key_packages) {
            Ok(details) => (details, None),
            Err(e) => match self.prove_device(&cx.services.auth, &key_packages) {
                Some(proof) => (None, Some(proof)),
                None => return Err(e),
            },
        };
        let changes = Changes {
            details,
            proof,
            added: key_packages.clone(),
            ..Changes::default()
        };
        let (commit_msg, welcome) = self.stage_changes(cx, changes)?;
        let welcome = welcome.ok_or_else(|| ChatError::generic("an add produced no Welcome"))?;

        // Commit sent prior to deferring, as the `StartPoint` must be known prior to creating invites
        let commit = self.send_pending_commit(cx, commit_msg)?;

        let invites = key_packages
            .iter()
            .map(|key_package| {
                crate::inbox_v2::create_invite_v3(
                    &SignerKey::from(key_package.leaf_node()),
                    &welcome,
                    &commit,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(invites))
    }

    fn from_group<S: ExternalServices>(
        cx: &ServiceContext<S>,
        mls_group: MlsGroup,
        start: Option<StartPoint>,
        keys: ReliabilityKeys,
    ) -> Result<Self, ChatError> {
        let convo_id = hex::encode(mls_group.group_id().as_slice());
        let channel = SdsChannel::new(cx, &convo_id, start, keys)?;
        let sync = GroupSyncState::new(
            cx.mls_identity.signer_key().clone(),
            mls_group.epoch().as_u64(),
            EpochFingerprint::from_group(&mls_group),
        );
        Ok(Self {
            convo_id,
            mls_group,
            channel,
            outbox: Vec::new(),
            deferred_commits: HashMap::default(),
            finality: finality::Timeout::new(COMMIT_FINALIZE_TIMEOUT),
            beacons: Beacons::default(),
            readds: VecDeque::new(),
            readd_attempt: 0,
            sync,
            reported_status: ConvoStatus::Paused,
            later_epoch_msgs: Vec::with_capacity(MAX_LATER_EPOCH_MSGS),
            debug_data: DebugState::default(),
            past_epochs: PastEpochs::default(),
            invitations: Invitations::default(),
            self_repair: readd::SelfRepair::default(),
            changes: Vec::new(),
            refused: VecDeque::new(),
            leaving: None,
            leaves: Vec::new(),
            #[cfg(feature = "test-support")]
            ignores_roles: false,
            wanted_removals: WantedRemovals::default(),
            additions: WantedAdditions::default(),
            revocations: Revocations::default(),
            devices: Devices::default(),
        })
    }
}

/// How long an asker waits for the Welcome that answers it: the repair is
/// finalized a commit timeout after it is sent, with room for a retry. Fixed,
/// so fast test commits don't shrink it under an SDS tick.
const READD_WELCOME_WAIT: Duration = Duration::from_secs(360);

/// A Welcome for a group we hold. Once we left it or were removed, any later
/// Welcome adds us again: a Welcome for a group we don't hold is accepted from
/// anyone too. Otherwise it is a re-add: accept it only while we wait for one or are forked,
/// only from a member of that group who vouched for the branch we asked, and
/// only past that branch's epoch.
/// Not proof of descent: a member we still list could build a lookalike group.
/// Read-only, so a Welcome that fails to install leaves the held group and the
/// pending re-add as they were.
fn held_group_to_replace<S: ExternalServices>(
    cx: &TxContext<'_, S>,
    staged: &StagedWelcome,
) -> Result<Option<MlsGroup>, ChatError> {
    let group_id = staged.group_context().group_id();
    let Some(held) =
        MlsGroup::load(&MlsAdapter::Convo(cx.kv), group_id).map_err(ChatError::generic)?
    else {
        return Ok(None);
    };
    let epoch = staged.group_context().epoch();
    if !held.is_active() || Replaced::read(cx.kv)?.has_left() {
        if epoch <= held.epoch() {
            return Err(ChatError::generic(
                "a Welcome no later than the end of our time in the group",
            ));
        }
        return Ok(Some(held));
    }
    let now = cx.services.clock.now();
    let convo_id = hex::encode(group_id.as_slice());
    let asked = cx.services.readd_pending.get(&convo_id);
    let target = match asked.filter(|target| now <= target.until) {
        Some(target) => target.clone(),
        None => unasked_target(cx, &convo_id, group_id)?.ok_or_else(|| {
            ChatError::generic(match asked {
                Some(_) => "a Welcome for a re-add we stopped waiting for",
                None => "a Welcome for a group we hold, and we did not ask to be re-added",
            })
        })?,
    };
    // Any old member could build a group under this id. Only one who vouched
    // for the branch we asked could be answering us, and its repair lands on
    // a later epoch.
    let sender = staged.welcome_sender().map_err(ChatError::generic)?;
    let sender = sender.signature_key().as_slice();
    if !held.members().any(|m| m.signature_key == sender) {
        return Err(ChatError::generic(
            "a Welcome for a group we hold, from outside it",
        ));
    }
    if !target.vouchers.iter().any(|v| v == sender) {
        return Err(ChatError::generic(
            "a Welcome from a member who did not vouch for the branch we asked",
        ));
    }
    if epoch.as_u64() <= target.epoch {
        return Err(ChatError::generic(
            "a Welcome no later than the branch we asked",
        ));
    }
    Ok(Some(held))
}

/// Whom we would ask to re-add us now, if the group is split. A member who was invited as the group split
/// is unknown to the other branch, so their request goes unanswered. Whoever invited them invites
/// them again, unasked, once on that branch.
fn unasked_target<S: ExternalServices>(
    cx: &TxContext<'_, S>,
    convo_id: &str,
    group_id: &GroupId,
) -> Result<Option<ReAddTarget>, ChatError> {
    let Some(held) =
        MlsGroup::load(&MlsAdapter::Convo(cx.kv), group_id).map_err(ChatError::generic)?
    else {
        return Ok(None);
    };
    let channel = SdsChannel::load(cx.services, cx.kv, convo_id)?;
    let held = state_store::load(cx.services, cx.kv, held, channel)?.data;
    if !held.should_ask() {
        return Ok(None);
    }
    let Ok((to, vouchers)) = held.beacons.seal_target() else {
        return Ok(None);
    };
    // While our side is as large, the others may come to us.
    if vouchers.len() <= held.beacons.still_with_us(&vouchers) {
        return Ok(None);
    }
    Ok(Some(ReAddTarget {
        // The inviter may already vouch for the state the Welcome admits to.
        epoch: to.epoch.saturating_sub(1),
        vouchers,
        until: cx.services.clock.now(),
    }))
}

/// Drop what the new group, stored under the same id, did not overwrite.
fn forget_held_group(
    kv: ScopedKvStore<'_>,
    held: &MlsGroup,
    new: &MlsGroup,
) -> Result<(), ChatError> {
    let storage = &MlsAdapter::Convo(kv);
    let group_id = held.group_id();
    let (epoch, leaf) = (held.epoch(), held.own_leaf_index());
    if (epoch, leaf) != (new.epoch(), new.own_leaf_index()) {
        storage
            .delete_encryption_epoch_key_pairs(group_id, &epoch, leaf.u32())
            .map_err(ChatError::generic)?;
    }
    // The leaf's own HPKE key pair is stored by public key, not by group.
    if let (Some(old), Some(fresh)) = (held.own_leaf_node(), new.own_leaf_node())
        && old.encryption_key() != fresh.encryption_key()
    {
        storage
            .delete_encryption_key_pair(old.encryption_key())
            .map_err(ChatError::generic)?;
    }
    storage
        .delete_own_leaf_nodes(group_id)
        .map_err(ChatError::generic)?;
    storage
        .clear_proposal_queue::<GroupId, ProposalRef>(group_id)
        .map_err(ChatError::generic)
}

impl GroupV3ConvoData {
    /// Subscribes to the group's address and arms its tick, once per process: a group replaced or
    /// reloaded in it keeps both.
    fn init<S: ExternalServices>(&self, cx: &mut ServiceContext<S>) -> Result<(), ChatError> {
        // Configure the delivery service to listen for the required delivery addresses.
        cx.ds
            .subscribe(&delivery_address_from_id(&self.convo_id))
            .map_err(ChatError::generic)?;
        cx.wakeup_service
            .wakeup_in(SDS_TICK_INTERVAL, self.convo_id.clone());
        Ok(())
    }

    fn default_outcome(&self) -> ConvoOutcome {
        ConvoOutcome::empty(self.convo_id.clone())
    }

    /// Reports the status once it differs from what the app last heard.
    fn report_status(&mut self, outcome: &mut ConvoOutcome) {
        let status = self.convo_status();
        if status != self.reported_status {
            self.reported_status = status;
            outcome
                .observations
                .push(Observation::StatusChanged(status));
        }
    }

    /// Our own `SyncStatus`.
    fn sync_status(&self) -> SyncStatus {
        let roster = self.signer_keys();
        let status = self.sync.local_status(&roster);
        // Packet headers show a split, but members see different headers. So the beacons say who
        // moves if they can, as they also say whom to ask and who answers.
        match (self.beacons.we_move(&self.followed()), status) {
            (Some(true), _) => SyncStatus::Forked,
            (Some(false), SyncStatus::Forked) => SyncStatus::Synced,
            _ => status,
        }
    }

    /// Whether to ask the other branch of a split group to take us back in. Also while it is unclear
    /// who moves, or both sides could think that the other does. A member that outranks us refuses.
    fn should_ask(&self) -> bool {
        if self.is_closed() {
            return false;
        }
        let followed = self.followed();
        match self.beacons.we_move(&followed) {
            Some(we_move) => we_move,
            None => self.beacons.seal_target().is_ok() && self.sync.diverged(&followed),
        }
    }

    /// The signers whose branch can be the group's: not those who went their own way with a commit
    /// that we refused.
    fn followed(&self) -> Vec<SignerKey> {
        let mut signers = self.signer_keys();
        signers.retain(|signer| !self.refused.iter().any(|(key, _)| key == signer.as_bytes()));
        signers
    }

    /// Queues what peers may have missed: invitations, and our beacon while the group is split.
    fn send_again(&mut self, now: Duration) {
        if self.sync.diverged(&self.signer_keys()) {
            self.beacons.send_again(now);
        }
        let invitations = self.invitations.due(&self.mls_group, now);
        self.outbox
            .extend(invitations.into_iter().map(Outgoing::Plain));
    }

    /// Our account's other installations in the group.
    fn siblings(&self) -> Vec<String> {
        let own = self.mls_group.own_leaf_node().map(|leaf| leaf.credential());
        let own_index = self.mls_group.own_leaf_index();
        let siblings = self
            .mls_group
            .members()
            .filter(|m| m.index != own_index && Some(&m.credential) == own)
            .map(|m| SignerKey::from(m.signature_key.as_slice()).to_string());
        siblings.collect()
    }

    /// Each current signer's key, ours included.
    fn signer_keys(&self) -> Vec<SignerKey> {
        self.mls_group
            .members()
            .map(|member| SignerKey::from(member.signature_key.as_slice()))
            .collect()
    }
}

impl GroupV3ConvoData {
    /// Call after merging any commit, ours or a peer's.
    fn enter_epoch<S: ExternalServices>(&mut self, cx: &mut ServiceContext<S>) {
        self.channel.advance_keys(cx, &self.mls_group);
        self.sync.on_epoch_change(
            self.mls_group.epoch().as_u64(),
            EpochFingerprint::from_group(&self.mls_group),
        );
        self.beacons
            .enter_epoch(cx, &self.mls_group, &self.convo_id);
    }

    fn receive_external<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        frame: &[u8],
    ) -> Result<ConvoOutcome, ChatError> {
        match external::admit_frame(frame) {
            Some(external::Inbound::Beacon(beacon)) => {
                let crypto = &cx.services.crypto;
                let keys = self.mls_group.members().map(|m| m.signature_key);
                let heard = self
                    .beacons
                    .receive_frame(crypto, &self.convo_id, keys, beacon, frame);
                // A joiner sends its beacon as it joins.
                if let Some(external::Branch { epoch, epoch_id }) = heard {
                    for signer in self.beacons.signers_of(epoch, &epoch_id) {
                        self.invitations.reached(&signer, epoch, &epoch_id);
                    }
                }
                Ok(self.default_outcome())
            }
            Some(external::Inbound::Sealed(msg)) => self.receive_sealed(cx, msg),
            None => {
                debug!(convo = %self.convo_id, "refused a malformed external frame");
                Ok(self.default_outcome())
            }
        }
    }
}

impl<S> GroupConvo<S> for GroupV3Convo
where
    S: ExternalServices,
{
    #[instrument(name = "groupv3.add_member", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = %ConvoId(&self.data.convo_id), epoch = self.data.mls_group.epoch().as_u64()))]
    fn add_signer(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        signers: &[SignerKey],
    ) -> Result<(), ChatError> {
        self.transaction(cx, |convo, cx| {
            convo.state.dispatch(&mut convo.data, |state, data| {
                state.add_signer(data, cx, signers)
            })
        })
    }

    /// Removes a list of signers from the group. Only an admin may.
    ///
    /// Caveats:
    ///   - a signer cannot remove themselves from the conversation.
    ///     Attempting to do so results in the entire call failing,
    ///     and no state being changed.
    #[instrument(name = "groupv3.remove_member", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = %ConvoId(&self.data.convo_id), epoch = self.data.mls_group.epoch().as_u64()))]
    fn remove_signer(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        signers: &[crate::SignerRef],
    ) -> Result<(), ChatError> {
        self.data.require_admin()?;
        self.transaction(cx, |convo, cx| {
            convo.state.dispatch(&mut convo.data, |state, data| {
                state.remove_signer(data, cx, signers)
            })
        })
    }

    fn change(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        change: GroupChange,
    ) -> Result<(), ChatError> {
        self.transaction(cx, |convo, cx| {
            convo.state.dispatch(&mut convo.data, |state, data| {
                state.change_details(data, cx, change)
            })
        })
    }

    fn leave(&mut self, cx: &mut ConvoContext<'_, S>) -> Result<(), ChatError> {
        self.transaction(cx, |convo, cx| {
            convo
                .state
                .dispatch(&mut convo.data, |state, data| state.leave(data, cx))
        })
    }

    fn roles(&self) -> Result<GroupRoles, ChatError> {
        self.data.refuse_direct("Roles")?;
        Ok(self.data.group_roles())
    }

    fn pending_changes(&self) -> Vec<GroupChange> {
        self.data.changes.clone()
    }

    #[cfg(feature = "test-support")]
    fn ignore_roles(&mut self) {
        self.data.ignores_roles = true;
    }

    fn request_readd(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        next_answerer: bool,
    ) -> Result<usize, ChatError> {
        self.data.request_readd(cx.services, next_answerer)
    }

    #[cfg(feature = "test-support")]
    fn force_readd(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        signer: crate::SignerRef,
    ) -> Result<(), ChatError> {
        self.transaction(cx, |convo, cx| convo.data.force_readd(cx, signer))
    }

    #[cfg(feature = "test-support")]
    fn forge_content(&self, data: &[u8]) -> Result<crate::AddressedEnvelope, ChatError> {
        let envelope = crate::proto::EnvelopeV1::decode(data).map_err(ChatError::generic)?;
        let message = EncryptedSdsMessage::decode(envelope.payload.as_ref())?;
        self.data.channel.forge_content(message)
    }
}

impl<S> Convo<S> for GroupV3Convo
where
    S: ExternalServices,
{
    #[instrument(name = "groupv3.send_content", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = %ConvoId(&self.data.convo_id), epoch = self.data.mls_group.epoch().as_u64()))]
    fn send_content(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        content: &[u8],
    ) -> Result<super::MessageId, ChatError> {
        self.transaction(cx, |convo, cx| {
            convo.state.dispatch(&mut convo.data, |state, data| {
                state.send_content(data, cx, content)
            })
        })
    }

    fn resend_content(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        message_id: &str,
    ) -> Result<(), ChatError> {
        self.transaction(cx, |convo, cx| {
            convo.state.dispatch(&mut convo.data, |state, data| {
                state.resend_content(data, cx, message_id)
            })
        })
    }

    /// Unwrap Envelope -> SDS -> MlsDecrypt -> DecodeFrame
    #[instrument(name = "groupv3.handle_frame", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = %ConvoId(&self.data.convo_id), epoch = self.data.mls_group.epoch().as_u64()))]
    fn handle_payload(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        payload: &[u8],
        delivery_info: Option<&DeliveryInfo>,
    ) -> Result<ConvoOutcome, ChatError> {
        if self.data.has_left_unremoved() {
            return Ok(self.data.default_outcome());
        }
        let message = EncryptedSdsMessage::decode(payload)?;
        self.transaction(cx, |convo, cx| {
            let data = &mut convo.data;
            let siblings = data.siblings();
            let output = data
                .channel
                .receive(cx.services, message, delivery_info, &siblings)?;
            let observations = data.handle_sds_output(cx, output);
            let mut outcome = ConvoOutcome {
                observations,
                ..data.default_outcome()
            };
            data.report_status(&mut outcome);
            Ok(outcome)
        })
    }

    #[instrument(name = "groupv3.wakeup", skip_all, fields(user_id = %cx.services.mls_identity.display_name(), signer = %Short(cx.services.mls_identity.signer_key().as_bytes()), convo = %ConvoId(&self.data.convo_id), epoch = self.data.mls_group.epoch().as_u64()))]
    fn wakeup(&mut self, cx: &mut ConvoContext<'_, S>) -> Result<ConvoOutcome, ChatError> {
        if self.data.is_out() {
            return self.close_down(cx);
        }
        cx.services
            .wakeup_service
            .wakeup_in(SDS_TICK_INTERVAL, self.data.convo_id.clone());
        let outcome = self.transaction(cx, |convo, cx| {
            let data = &mut convo.data;
            let output = data.channel.tick(cx.services);
            let mut observations = data.handle_sds_output(cx, output);

            let epoch = data.mls_group.epoch().as_u64();
            if let Some(fingerprint) =
                data.finality
                    .finalized(cx.services.clock.now(), epoch, &data.debug_data)
            {
                match data.land_commit(cx, &fingerprint) {
                    Ok(outcome) => {
                        observations.extend(outcome.observations);
                        observations.extend(data.handle_later_epoch_msgs(cx));
                    }
                    Err(e) => {
                        warn!(convo = %data.convo_id, error = %e, "failed to finalize deferred commit")
                    }
                }
            }
            if !data.is_closed() {
                data.send_again(cx.services.clock.now());
            }
            observations.extend(convo.state.advance(data, cx));

            let due = data.due_removals(cx.services);
            if !due.is_empty() {
                let due: Vec<_> = due.iter().collect();
                info!(convo = %data.convo_id, signers = due.len(), "removing members again, or after a revocation");
                let sent = convo
                    .state
                    .dispatch(data, |state, data| state.remove_signer(data, cx, &due));
                if let Err(e) = sent {
                    warn!(convo = %data.convo_id, error = %e, "removal not sent, trying again");
                }
            }
            let due = data.due_additions(cx.services);
            if !due.is_empty() {
                info!(convo = %data.convo_id, signers = due.len(), "adding members again");
                let sent = convo
                    .state
                    .dispatch(data, |state, data| state.add_signer(data, cx, &due));
                match sent {
                    Ok(()) => data.additions.sent(),
                    Err(
                        e @ (ChatError::NotAnAdmin
                        | ChatError::InviteNeedsAdmin
                        | ChatError::LastAdmin),
                    ) => {
                        warn!(convo = %data.convo_id, error = %e, "giving up on adding members");
                        observations.push(data.give_up_additions(&due));
                    }
                    Err(e) => {
                        warn!(convo = %data.convo_id, error = %e, "addition not sent, trying again");
                        data.additions.failed(cx.services.clock.now());
                    }
                }
            }
            if let Some(device) = data.due_device(cx.services) {
                info!(convo = %data.convo_id, signer = %device, "adding a member's other installation");
                let sent = convo
                    .state
                    .dispatch::<S, _>(data, |_, data| state::add_device(data, cx, device.clone()));
                if let Err(e) = sent {
                    warn!(convo = %data.convo_id, error = %e, "installation not added, trying again");
                    data.devices.failed(&device, cx.services.clock.now());
                }
            }

            let mut outcome = ConvoOutcome {
                observations,
                ..data.default_outcome()
            };
            data.report_status(&mut outcome);
            Ok(outcome)
        })?;
        self.data.repair_if_due(cx.services);
        Ok(outcome)
    }

    fn handle_delivery_report(
        &mut self,
        message_id: &str,
        info: &DeliveryInfo,
    ) -> Result<(), ChatError> {
        self.data.channel.handle_delivery_report(message_id, info)
    }

    fn additional_convo_ids(&self) -> Vec<(ConversationId, PayloadTag)> {
        vec![(recovery_convo_id(&self.data.convo_id), RECOVERY)]
    }

    /// Unwrap Envelope -> GroupV3External
    fn handle_additional_payload(
        &mut self,
        cx: &mut ConvoContext<'_, S>,
        tag: PayloadTag,
        payload: &[u8],
    ) -> Result<ConvoOutcome, ChatError> {
        match tag {
            RECOVERY => self.transaction(cx, |convo, cx| {
                let data = &mut convo.data;
                let mut outcome = data.receive_external(cx, payload)?;
                data.report_status(&mut outcome);
                Ok(outcome)
            }),
            _ => Err(ChatError::generic("unknown payload tag")),
        }
    }
}

impl Identified for GroupV3Convo {
    fn id(&self) -> ConversationIdRef<'_> {
        &self.data.convo_id
    }
}

impl GroupV3Convo {
    pub(crate) const TYPE_NAME: &'static str = "GroupV3";
}

impl Typed for GroupV3Convo {
    fn type_name(&self) -> &'static str {
        Self::TYPE_NAME
    }
}

impl HasStatus for GroupV3Convo {
    fn status(&self) -> ConvoStatus {
        self.data.convo_status()
    }
}

impl Debuggable for GroupV3Convo {
    fn debug_data(&self) -> DebugData {
        let group = &self.data.mls_group;
        DebugData::from_iter([
            ("epoch".to_owned(), group.epoch().as_u64().into()),
            (
                "epoch_fingerprint".to_owned(),
                EpochFingerprint::from_group(group).to_string().into(),
            ),
            ("members".to_owned(), self.data.members_debug_data().into()),
        ])
    }
}

impl ConvoBase for GroupV3Convo {
    fn signers(&self) -> Result<Vec<Signer>, ChatError> {
        mls_groups::signers(&self.data.mls_group)
    }

    fn pending_signers(&self) -> Result<Vec<Signer>, ChatError> {
        mls_groups::pending_signers(&self.data.mls_group)
    }

    fn can_send(&self) -> bool {
        !self.data.is_closed()
    }

    fn has_left(&self) -> bool {
        self.data.leaving.is_some()
    }

    fn metadata(&self) -> Option<ConvoMetadata> {
        mls_groups::metadata(&self.data.mls_group)
    }
}

impl GroupV3ConvoData {
    /// Each signer's `SyncStatus`, and the newest epoch we know it at.
    fn members_debug_data(&self) -> Vec<serde_json::Value> {
        let signer_keys = self.signer_keys();
        let own_signer_key = self
            .mls_group
            .own_leaf_node()
            .map(|leaf| SignerKey::from(leaf.signature_key().as_slice()));
        let local_epoch_data = self.sync.local_epoch_data();
        signer_keys
            .iter()
            .map(|signer_key| {
                let status = self.sync.status(signer_key, &signer_keys);
                let mut member = DebugData::from_iter([
                    ("signer".to_owned(), signer_key.to_string().into()),
                    ("sync".to_owned(), status.to_string().into()),
                ]);
                let epoch_data = if own_signer_key.as_ref() == Some(signer_key) {
                    Some(&local_epoch_data)
                } else {
                    self.sync.remote_epoch_data(signer_key)
                };
                if let Some((epoch, fingerprint)) = epoch_data.and_then(|data| data.iter().next()) {
                    member.insert("epoch".to_owned(), epoch.into());
                    member.insert(
                        "epoch_fingerprint".to_owned(),
                        fingerprint.to_string().into(),
                    );
                }
                member.into()
            })
            .collect()
    }
}
