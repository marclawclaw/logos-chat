//! What each `StateOps` call does unless a state overrides it.
use crate::conversation::{MessageId, mls_groups};
use crate::service_context::TxContext;
use crate::{ChatError, ExternalServices, Signer, SignerKey, SignerRef};

use super::super::{Frame, GroupV3ConvoData};
use super::StateUpdate;

pub(super) fn add_signer<S: ExternalServices>(
    data: &mut GroupV3ConvoData,
    cx: &mut TxContext<'_, S>,
    signers: &[SignerKey],
) -> Result<StateUpdate<()>, ChatError> {
    let invited = commit_add(data, cx, signers)?;
    data.want_added(cx.services, &invited);
    Ok(StateUpdate::stay(()))
}

/// Adds another installation of a member. The user asked for none of it, so nobody remembers it: if
/// the commit is lost, the installation is missing still, unless its account is out by then.
pub(in crate::conversation::group_v3) fn add_device<S: ExternalServices>(
    data: &mut GroupV3ConvoData,
    cx: &mut TxContext<'_, S>,
    signer: SignerKey,
) -> Result<StateUpdate<()>, ChatError> {
    commit_add(data, cx, &[signer])?;
    Ok(StateUpdate::stay(()))
}

/// Returns whom the commit adds.
fn commit_add<S: ExternalServices>(
    data: &mut GroupV3ConvoData,
    cx: &mut TxContext<'_, S>,
    signers: &[SignerKey],
) -> Result<Vec<Signer>, ChatError> {
    let Some(invites) = data.stage_add(cx, signers)? else {
        return Ok(Vec::new());
    };
    let invited = mls_groups::pending_signers(&data.mls_group)?;
    data.defer_pending_commit(cx.services, invites)?;
    Ok(invited)
}

pub(super) fn remove_signer<S: ExternalServices>(
    data: &mut GroupV3ConvoData,
    cx: &mut TxContext<'_, S>,
    signers: &[SignerRef],
) -> Result<StateUpdate<()>, ChatError> {
    let leaves: Vec<_> = data
        .mls_group
        .members()
        .filter(|m| signers.iter().any(|s| m.signature_key == s.as_bytes()))
        .map(|m| m.index)
        .collect();
    if leaves.is_empty() {
        data.withdraw_addition(signers)?;
        return Ok(StateUpdate::stay(()));
    }

    let (commit_msg, _welcome, _) = data
        .mls_group
        .remove_members(&cx.mls(), &cx.services.mls_identity, &leaves)
        .map_err(ChatError::generic)?;

    data.send_pending_commit(cx, commit_msg)?;
    data.defer_pending_commit(cx.services, vec![])?;
    data.want_removed(signers);
    data.additions.forget(signers);
    Ok(StateUpdate::stay(()))
}

pub(super) fn send_content<S: ExternalServices>(
    data: &mut GroupV3ConvoData,
    cx: &mut TxContext<'_, S>,
    content: &[u8],
) -> Result<StateUpdate<MessageId>, ChatError> {
    let frame = Frame::from_content(content);
    let message_id = data.send_frame(cx, frame)?;
    Ok(StateUpdate::stay(message_id))
}

pub(super) fn resend_content<S: ExternalServices>(
    data: &mut GroupV3ConvoData,
    cx: &mut TxContext<'_, S>,
    message_id: &str,
) -> Result<StateUpdate<()>, ChatError> {
    let epoch = data.mls_group.epoch().as_u64();
    let message = data.channel.resend(cx.services, message_id, epoch)?;
    data.outbox.push(message);
    Ok(StateUpdate::stay(()))
}
