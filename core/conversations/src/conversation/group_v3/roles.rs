//! Who may commit what.
//!
//! - The roles travel in the group's metadata extension. Admins are participants, so each
//!   installation of an admin's is one.
//! - A client refuses to make a change its participant has no right to, in every group with roles.
//! - A member refuses such a commit from anyone else only while every leaf lists
//!   [`ROLES_PROPOSAL_TYPE`]. A member who doesn't know roles accepts any commit, and would be split
//!   from those who refuse it, so with one in the group everybody follows the commit.
//! - A commit is judged against the epoch it was made in, on arrival, and only on what every
//!   member holds at that epoch: each must come to the same verdict, or the group splits.
//! - Only an admin, or the admin's account itself, can seat a leaf under an admin's name. So a leaf
//!   that carries one is an admin's, and its commits need no word from the auth service, whose
//!   answers differ by member and hour.
//! - A repair removes a leaf too, and so does answering a member who left, whoever makes the
//!   commit. It then carries the request the leaf's owner signed for it, in a proposal of our own.
//! - Any member may add another installation of an account that is seated, an admin's too, where
//!   every leaf lists [`DEVICES_PROPOSAL_TYPE`]. The commit then carries what the account published
//!   to endorse it, in the same kind of proposal. Otherwise a group whose one admin lost their
//!   computer would stay without them.

use std::collections::BTreeSet;

use openmls::extensions::Extensions;
use openmls::group::{GroupContext, Member, MlsGroup, StagedCommit};
use openmls::key_packages::KeyPackage;
use openmls::prelude::{
    Credential, CustomProposal, LeafNode, LeafNodeIndex, MlsMessageOut, Proposal, ProposalType,
};
use openmls::treesync::Node;
use openmls_traits::crypto::OpenMlsCrypto;
use prost::{Message, Oneof};
use tracing::warn;

use crate::conversation::mls_extensions::{
    ConvoMetaInfo, DEVICES_PROPOSAL_TYPE, ROLES_PROPOSAL_TYPE, Roles,
};
use crate::conversation::mls_groups;
use crate::conversation::mls_storage::MlsAdapter;
use crate::conversation::mls_utils::EpochFingerprint;
use crate::service_context::TxContext;
use crate::service_traits::AuthService;
use crate::types::{GroupRoles, InvitePolicy};
use crate::{ChatError, ExternalServices, ParticipantId, SignerKey};

use super::GroupV3ConvoData;
use super::leave::LeaveRequest;
use super::payloads::EpochData;
use super::sealed::{self, ReAddRequest, SealedMessage};

/// Authors of refused commits remembered.
const REFUSED_RETAINED: usize = 16;

/// Why a commit is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// It comes from outside the group.
    Outsider,
    /// Its author's leaf would change hands, or stop listing roles.
    LeafChanged,
    /// It removes someone, and its author is no admin and shows no request of theirs.
    Removal,
    /// It adds someone whom its author may not.
    Invite,
    /// It changes the group's details, and its author is no admin.
    Details,
    /// It carries a proposal this protocol has no use for.
    Proposal,
}

/// What lets a member who is no admin remove another's leaf, or add one.
#[derive(Clone, PartialEq, Message)]
pub(super) struct Proof {
    #[prost(oneof = "ProofKind", tags = "1, 2, 3")]
    pub kind: Option<ProofKind>,
}

#[derive(Clone, PartialEq, Oneof)]
pub(super) enum ProofKind {
    /// The owner asked for its leaf to be replaced.
    #[prost(message, tag = "1")]
    ReAdd(ReAddRequest),
    /// The owner left for good.
    #[prost(message, tag = "2")]
    Leave(LeaveRequest),
    /// The account that the added leaves name, which has a seat already, endorses them here.
    #[prost(message, tag = "3")]
    Device(Endorsement),
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Endorsement {
    /// See [`AuthService::endorsement`].
    #[prost(bytes = "vec", tag = "1")]
    pub bytes: Vec<u8>,
}

impl Endorsement {
    /// Whether this is the word of one account in `seated` for every leaf in `added`.
    fn covers(
        &self,
        auth: &impl AuthService,
        seated: &BTreeSet<ParticipantId>,
        added: &[&LeafNode],
    ) -> bool {
        let Some(first) = added.first() else {
            return false;
        };
        let account = participant_of(first.credential());
        seated.contains(&account)
            && added.iter().all(|leaf| {
                participant_of(leaf.credential()) == account
                    && knows_roles(leaf)
                    && auth.is_endorsed_in(&self.bytes, &account, &SignerKey::from(*leaf))
            })
    }
}

/// The roles as they stand among the participants seated.
pub(super) struct Standing {
    /// As the group carries them. `None` in a group without.
    pub roles: Option<Roles>,
    pub seated: BTreeSet<ParticipantId>,
}

impl Standing {
    pub(super) fn of(group: &MlsGroup) -> Self {
        Self {
            roles: mls_groups::info(group).and_then(|info| info.roles),
            seated: group
                .members()
                .map(|m| participant_of(&m.credential))
                .collect(),
        }
    }

    /// The admins seated, and everybody when there are none: a group whose admins are all gone
    /// must stay in somebody's hands.
    pub(super) fn admins(&self) -> BTreeSet<ParticipantId> {
        let admins: BTreeSet<_> = self
            .roles
            .iter()
            .flat_map(|roles| roles.admins.intersection(&self.seated).cloned())
            .collect();
        if admins.is_empty() {
            self.seated.clone()
        } else {
            admins
        }
    }

    pub(super) fn invite_policy(&self) -> InvitePolicy {
        self.roles
            .as_ref()
            .map_or(InvitePolicy::Everyone, |roles| roles.invite_policy)
    }

    /// Whether a member who is no admin may add an installation of `participant`.
    pub(super) fn lets_anybody_add(&self, participant: &ParticipantId) -> bool {
        self.invite_policy() == InvitePolicy::Everyone && !self.admins().contains(participant)
    }

    /// The roles with the admins it names all seated, as a change to them starts from.
    pub(super) fn effective(&self) -> Roles {
        Roles {
            admins: self.admins(),
            invite_policy: self.invite_policy(),
        }
    }
}

pub(super) fn participant_of(credential: &Credential) -> ParticipantId {
    ParticipantId::from(credential.serialized_content())
}

fn knows(leaf: &LeafNode, proposal: u16) -> bool {
    leaf.capabilities()
        .proposals()
        .contains(&ProposalType::Custom(proposal))
}

fn knows_roles(leaf: &LeafNode) -> bool {
    knows(leaf, ROLES_PROPOSAL_TYPE)
}

/// Every leaf of the group. OpenMLS shows members without their capabilities, and its exported
/// tree only to serde.
fn leaves(group: &MlsGroup) -> Result<Vec<LeafNode>, ChatError> {
    let tree = serde_json::to_value(group.export_ratchet_tree()).map_err(ChatError::generic)?;
    let nodes: Vec<Option<Node>> = serde_json::from_value(tree).map_err(ChatError::generic)?;
    Ok(nodes
        .into_iter()
        .flatten()
        .filter_map(|node| match node {
            Node::LeafNode(leaf) => Some(*leaf),
            Node::ParentNode(_) => None,
        })
        .collect())
}

/// The keys of the members whose client knows roles.
pub(super) fn keys_knowing_roles(group: &MlsGroup) -> Result<BTreeSet<Vec<u8>>, ChatError> {
    Ok(leaves(group)?
        .iter()
        .filter(|leaf| knows_roles(leaf))
        .map(|leaf| leaf.signature_key().as_slice().to_vec())
        .collect())
}

/// Whether the group has roles and every member's client holds commits to them.
pub(super) fn is_enforced(group: &MlsGroup) -> bool {
    if mls_groups::info(group).is_none_or(|info| info.roles.is_none()) {
        return false;
    }
    match keys_knowing_roles(group) {
        Ok(keys) => keys.len() == group.members().count(),
        Err(e) => {
            warn!(error = %e, "could not read the group's leaves");
            false
        }
    }
}

/// Whether any member may add another installation of a seated account, in a group with roles.
pub(super) fn knows_devices(group: &MlsGroup) -> bool {
    is_enforced(group)
        && leaves(group)
            .is_ok_and(|leaves| leaves.iter().all(|leaf| knows(leaf, DEVICES_PROPOSAL_TYPE)))
}

/// The group's details with every admin who is not in `seated` taken off the list, or `None` when
/// there is none. One who comes back comes back as an ordinary member.
fn without_gone_admins(
    group: &MlsGroup,
    seated: &BTreeSet<ParticipantId>,
) -> Option<ConvoMetaInfo> {
    let mut info = mls_groups::info(group)?;
    let roles = info.roles.as_mut()?;
    let before = roles.admins.len();
    roles.admins.retain(|admin| seated.contains(admin));
    (roles.admins.len() < before).then_some(info)
}

/// Judges a commit `author` made in the group's current epoch.
pub(super) fn judge(
    crypto: &impl OpenMlsCrypto,
    auth: &impl AuthService,
    convo_id: &str,
    group: &MlsGroup,
    author: Option<&Member>,
    commit: &StagedCommit,
) -> Result<(), Refusal> {
    if !is_enforced(group) {
        return Ok(());
    }
    let author = author.ok_or(Refusal::Outsider)?;
    if let Some(leaf) = commit.update_path_leaf_node()
        && !(leaf.signature_key().as_slice() == author.signature_key
            && *leaf.credential() == author.credential
            && knows_roles(leaf))
    {
        return Err(Refusal::LeafChanged);
    }

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut details = None;
    let mut proof = None;
    for queued in commit.queued_proposals() {
        match queued.proposal() {
            Proposal::Add(add) => added.push(add.key_package().leaf_node()),
            Proposal::Remove(remove) => {
                removed.extend(group.member_at(remove.removed()));
            }
            Proposal::GroupContextExtensions(change) => details = Some(change.extensions()),
            Proposal::Custom(custom)
                if custom.proposal_type() == ROLES_PROPOSAL_TYPE && proof.is_none() =>
            {
                let decoded = Proof::decode(custom.payload()).ok();
                proof = Some(decoded.and_then(|p| p.kind).ok_or(Refusal::Proposal)?);
            }
            _ => return Err(Refusal::Proposal),
        }
    }

    let standing = Standing::of(group);
    if standing
        .admins()
        .contains(&participant_of(&author.credential))
    {
        return Ok(());
    }

    // From here on the author is no admin.
    let mut is_readd = false;
    match &proof {
        None if removed.is_empty() => {}
        None => return Err(Refusal::Removal),
        Some(ProofKind::ReAdd(req)) => {
            // It was sealed to the state the commit builds on.
            let sealed_to = SealedMessage {
                epoch: group.epoch().as_u64(),
                epoch_id: EpochFingerprint::from_group(group).to_string(),
                ..Default::default()
            };
            let is_asked = matches!(removed.as_slice(), [stale]
                if stale.signature_key == req.signer_key.as_ref()
                    && matches!(added.as_slice(), [fresh]
                        if fresh.signature_key().as_slice() == stale.signature_key
                            && *fresh.credential() == stale.credential))
                && req.answerer.as_ref() == author.signature_key
                && sealed::verify_request(crypto, convo_id, req, &sealed_to);
            if !is_asked {
                return Err(Refusal::Removal);
            }
            is_readd = true;
        }
        Some(ProofKind::Leave(req)) => {
            if !added.is_empty() || !req.covers(crypto, auth, convo_id, &removed) {
                return Err(Refusal::Removal);
            }
        }
        Some(ProofKind::Device(endorsement)) => {
            let is_allowed = removed.is_empty()
                && details.is_none()
                && knows_devices(group)
                && endorsement.covers(auth, &standing.seated, &added);
            return is_allowed.then_some(()).ok_or(Refusal::Invite);
        }
    }

    let gone: BTreeSet<_> = removed.iter().map(|m| m.index).collect();
    let seated = seated_without(group, &gone);
    if let Some(change) = details {
        // The one change open to anybody: an admin who left is taken off the list.
        let allowed = without_gone_admins(group, &seated)
            .and_then(|info| mls_groups::extensions_with_info(group, &info).ok());
        if is_readd || allowed.as_ref() != Some(change) {
            return Err(Refusal::Details);
        }
    }

    if !is_readd && !added.is_empty() && standing.invite_policy() == InvitePolicy::Admins {
        return Err(Refusal::Invite);
    }
    let admins = match details {
        Some(change) => mls_groups::info_in(change).and_then(|info| info.roles),
        None => standing.roles,
    }
    .map(|roles| roles.admins)
    .unwrap_or_default();
    for leaf in added {
        let is_admins = !is_readd && admins.contains(&participant_of(leaf.credential()));
        if is_admins || !knows_roles(leaf) {
            return Err(Refusal::Invite);
        }
    }
    Ok(())
}

/// The participants who keep a leaf once those at `gone` are removed.
fn seated_without(group: &MlsGroup, gone: &BTreeSet<LeafNodeIndex>) -> BTreeSet<ParticipantId> {
    group
        .members()
        .filter(|m| !gone.contains(&m.index))
        .map(|m| participant_of(&m.credential))
        .collect()
}

/// What goes into one commit.
#[derive(Default)]
pub(super) struct Changes {
    pub removed: Vec<LeafNodeIndex>,
    pub added: Vec<KeyPackage>,
    pub details: Option<Extensions<GroupContext>>,
    pub proof: Option<ProofKind>,
}

impl GroupV3ConvoData {
    pub(super) fn own_participant(&self) -> Result<ParticipantId, ChatError> {
        self.mls_group
            .own_leaf_node()
            .map(|leaf| participant_of(leaf.credential()))
            .ok_or(ChatError::NotAGroupMember)
    }

    pub(super) fn group_roles(&self) -> GroupRoles {
        let standing = Standing::of(&self.mls_group);
        GroupRoles {
            admins: standing.admins().into_iter().collect(),
            invite_policy: standing.invite_policy(),
            is_enforced: is_enforced(&self.mls_group),
        }
    }

    /// Fails unless our participant is an admin.
    pub(super) fn require_admin(&self) -> Result<(), ChatError> {
        #[cfg(feature = "test-support")]
        if self.ignores_roles {
            return Ok(());
        }
        let admins = Standing::of(&self.mls_group).admins();
        if admins.contains(&self.own_participant()?) {
            Ok(())
        } else {
            Err(ChatError::NotAnAdmin)
        }
    }

    /// The change to the details that comes with removing the leaves at `gone`, if an admin goes.
    pub(super) fn details_without_gone_admins(
        &self,
        gone: &BTreeSet<LeafNodeIndex>,
    ) -> Result<Option<Extensions<GroupContext>>, ChatError> {
        let group = &self.mls_group;
        without_gone_admins(group, &seated_without(group, gone))
            .map(|info| mls_groups::extensions_with_info(group, &info))
            .transpose()
    }

    /// The change to the details that comes with an add, if one does: an admin who left and comes
    /// back is taken off the list. Fails if our participant may not add these.
    pub(super) fn authorize_add(
        &self,
        key_packages: &[KeyPackage],
    ) -> Result<Option<Extensions<GroupContext>>, ChatError> {
        let group = &self.mls_group;
        let standing = Standing::of(group);
        let Some(roles) = &standing.roles else {
            return Ok(None);
        };
        let added: BTreeSet<_> = key_packages
            .iter()
            .map(|kp| participant_of(kp.leaf_node().credential()))
            .collect();
        match self.require_admin() {
            Ok(()) => {}
            // Any installation under an admin's name is an admin, so only one of them adds more.
            Err(ChatError::NotAnAdmin)
                if standing.invite_policy() == InvitePolicy::Everyone
                    && added.is_disjoint(&standing.admins()) =>
            {
                if !key_packages.iter().all(|kp| knows_roles(kp.leaf_node())) {
                    return Err(ChatError::InviteNeedsAdmin);
                }
            }
            Err(e) => return Err(e),
        }
        let returns = added
            .difference(&standing.seated)
            .any(|participant| roles.admins.contains(participant));
        if !returns {
            return Ok(None);
        }
        self.details_without_gone_admins(&BTreeSet::new())
    }

    /// What lets us add `key_packages` where the roles alone don't: they are installations of one
    /// account that is in the group, and it says so itself.
    pub(super) fn prove_device(
        &self,
        auth: &impl AuthService,
        key_packages: &[KeyPackage],
    ) -> Option<ProofKind> {
        let added: Vec<_> = key_packages.iter().map(|kp| kp.leaf_node()).collect();
        let account = participant_of(added.first()?.credential());
        let bytes = auth.endorsement(&account)?;
        let endorsement = Endorsement { bytes };
        let seated = Standing::of(&self.mls_group).seated;
        (knows_devices(&self.mls_group) && endorsement.covers(auth, &seated, &added))
            .then_some(ProofKind::Device(endorsement))
    }

    /// Stages one commit with all of `changes`, and returns it with the Welcome for those it adds.
    /// The commit takes effect here only once it is finalized.
    pub(super) fn stage_changes<S: ExternalServices>(
        &mut self,
        cx: &mut TxContext<'_, S>,
        changes: Changes,
    ) -> Result<(MlsMessageOut, Option<MlsMessageOut>), ChatError> {
        // The builder skips the checks the group's own methods make, and would replace a pending
        // commit.
        if self.mls_group.pending_commit().is_some() {
            return Err(ChatError::generic(
                "cannot change the group: a commit is pending",
            ));
        }
        if !self.mls_group.is_active() {
            return Err(ChatError::generic(
                "cannot change the group: not a member of it",
            ));
        }
        let Changes {
            removed,
            added,
            details,
            proof,
        } = changes;
        let joiner_keys = if added.is_empty() {
            None
        } else {
            Some(self.channel.joiner_keys_extension(&self.mls_group)?)
        };
        // Only a group whose every member knows the proposal takes one with it.
        let proof = proof
            .filter(|_| is_enforced(&self.mls_group))
            .map(|kind| Proof { kind: Some(kind) }.encode_to_vec())
            .map(|payload| {
                Proposal::Custom(Box::new(CustomProposal::new(ROLES_PROPOSAL_TYPE, payload)))
            });

        let storage = MlsAdapter::Convo(cx.kv);
        let mut builder = self
            .mls_group
            .commit_builder()
            .propose_removals(removed)
            .propose_adds(added)
            .add_proposals(proof)
            .force_self_update(true);
        if let Some(details) = details {
            builder = builder
                .propose_group_context_extensions(details)
                .map_err(ChatError::generic)?;
        }
        let mut builder = builder.load_psks(&storage).map_err(ChatError::generic)?;
        if let Some(keys) = joiner_keys {
            builder = builder
                .create_group_info_with_extensions([keys])
                .map_err(ChatError::generic)?;
        }
        let bundle = builder
            // Only the Welcome's encrypted GroupInfo: an exported one would carry the keys.
            .create_group_info(false)
            .build(
                &cx.services.crypto,
                &cx.services.crypto,
                &cx.services.mls_identity,
                |_| true,
            )
            .map_err(ChatError::generic)?
            .stage_commit(&cx.mls())
            .map_err(ChatError::generic)?;
        let (commit, welcome, _) = bundle.into_messages();
        Ok((commit, welcome))
    }

    /// Remembers that `author` went its own way from our current epoch on.
    pub(super) fn refuse_author(&mut self, author: &Member) {
        let author = author.signature_key.clone();
        self.sync.forget_signer(&SignerKey::from(author.as_slice()));
        self.refused.retain(|(key, _)| *key != author);
        if self.refused.len() == REFUSED_RETAINED {
            self.refused.pop_front();
        }
        self.refused
            .push_back((author, self.mls_group.epoch().as_u64()));
    }

    /// Whether `sender` reports epochs it reached with a commit we refused. They are no news of
    /// the group, and would have us wait for commits that never come.
    pub(super) fn is_astray(&self, sender: &SignerKey, epoch_data: &EpochData) -> bool {
        self.refused.iter().any(|(author, since)| {
            author == sender.as_bytes()
                && epoch_data.iter().any(|(epoch, _)| epoch > *since)
                && !self.sync.shares_epoch_after(epoch_data, *since)
        })
    }
}
