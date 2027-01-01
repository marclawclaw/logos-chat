use openmls::{
    extensions::{
        Extension, ExtensionType, Extensions, RequiredCapabilitiesExtension, UnknownExtension,
    },
    group::{GroupContext, GroupId, MlsGroup, MlsGroupCreateConfig, MlsGroupJoinConfig},
    prelude::SenderRatchetConfiguration,
};
use openmls_traits::random::OpenMlsRand;

use crate::{
    ChatError, ExternalServices, Signer,
    conversation::{
        ConversationId,
        mls_extensions::{
            ConvoMetaInfo, GROUP_METADATA_EXTENSION_TYPE, capabilities_with_group_metadata,
        },
    },
    errors::TypeConversionError,
    service_context::TxContext,
};

pub(crate) fn signers(group: &MlsGroup) -> Result<Vec<crate::Signer>, ChatError> {
    let signers: Result<Vec<Signer>, TypeConversionError> =
        group.members().map(|m| Signer::from_member(&m)).collect();

    Ok(signers?)
}

/// The signers added by the group's pending commit. openmls holds a pending commit only for
/// one this member created and has not merged yet.
pub(crate) fn pending_signers(group: &MlsGroup) -> Result<Vec<crate::Signer>, super::ChatError> {
    let Some(commit) = group.pending_commit() else {
        return Ok(Vec::new());
    };
    let signers: Result<Vec<Signer>, TypeConversionError> = commit
        .add_proposals()
        .map(|add| Signer::from_leaf_node(add.add_proposal().key_package().leaf_node()))
        .collect();

    Ok(signers?)
}

pub(crate) fn metadata(group: &MlsGroup) -> Option<crate::ConvoMetadata> {
    info(group).map(Into::into)
}

/// The group's name, description and roles.
pub(crate) fn info(group: &MlsGroup) -> Option<ConvoMetaInfo> {
    info_in(group.extensions())
}

pub(crate) fn info_in(extensions: &Extensions<GroupContext>) -> Option<ConvoMetaInfo> {
    extensions.iter().find_map(|ext| {
        if let Extension::Unknown(ext_type, UnknownExtension(bytes)) = ext
            && *ext_type == GROUP_METADATA_EXTENSION_TYPE
        {
            return ConvoMetaInfo::from_extension_bytes(bytes).ok();
        };
        None
    })
}

/// The group's extensions with `info` in place of what they hold of it. MLS takes an extension of
/// our own in a change only if the same change requires every leaf to list it, which each does.
pub(crate) fn extensions_with_info(
    group: &MlsGroup,
    info: &ConvoMetaInfo,
) -> Result<Extensions<GroupContext>, ChatError> {
    let mut extensions = group.extensions().clone();
    extensions
        .add_or_replace(info_extension(info))
        .map_err(ChatError::generic)?;
    let required = [ExtensionType::Unknown(GROUP_METADATA_EXTENSION_TYPE)];
    if extensions.required_capabilities().is_none() {
        extensions
            .add(Extension::RequiredCapabilities(
                RequiredCapabilitiesExtension::new(&required, &[], &[]),
            ))
            .map_err(ChatError::generic)?;
    }
    Ok(extensions)
}

fn info_extension(info: &ConvoMetaInfo) -> Extension {
    Extension::Unknown(
        GROUP_METADATA_EXTENSION_TYPE,
        UnknownExtension(info.to_extension_bytes()),
    )
}

// A message stays readable until one this many newer from its sender is
// decrypted. Covers logos-delivery's reconnect backfill: up to 20 missed
// messages, handed over after newer live ones.
const OUT_OF_ORDER_TOLERANCE: u32 = 32;

/// Epochs whose messages still open after the commit that ended them. A member who has yet to hear of
/// the commit writes in the epoch before it, and may have missed a few. OpenMLS keeps none unless
/// told to. Each one kept is an epoch that a stolen device gives away.
pub const MAX_PAST_EPOCHS: usize = 5;

pub fn group_create_config(info: &ConvoMetaInfo) -> MlsGroupCreateConfig {
    let extensions =
        Extensions::from_vec(vec![info_extension(info)]).expect("compile time validated");

    MlsGroupCreateConfig::builder()
        .ciphersuite(crate::inbox_v2::CIPHER_SUITE)
        .capabilities(capabilities_with_group_metadata())
        .max_past_epochs(MAX_PAST_EPOCHS)
        .sender_ratchet_configuration(sender_ratchet_config())
        .use_ratchet_tree_extension(true) // Embed the ratchet tree in the Welcome so joiners can build the group
        .with_group_context_extensions(extensions)
        .build()
}

pub fn group_join_config() -> MlsGroupJoinConfig {
    MlsGroupJoinConfig::builder()
        .max_past_epochs(MAX_PAST_EPOCHS)
        .sender_ratchet_configuration(sender_ratchet_config())
        .use_ratchet_tree_extension(true)
        .build()
}

pub fn sender_ratchet_config() -> SenderRatchetConfiguration {
    let default = SenderRatchetConfiguration::default();
    SenderRatchetConfiguration::new(OUT_OF_ORDER_TOLERANCE, default.maximum_forward_distance())
}

/// A fresh conversation id, the hex of a random MLS group id, minted before the group so the
/// scope holding it can be bound first.
pub fn mint_convo_id(rand: &impl OpenMlsRand) -> ConversationId {
    convo_id_for(&GroupId::random(rand))
}

/// The conversation id an MLS group id spells.
pub fn convo_id_for(group_id: &GroupId) -> ConversationId {
    hex::encode(group_id.as_slice())
}

/// The MLS group id a conversation id carries.
pub fn group_id_for(convo_id: &str) -> Result<GroupId, ChatError> {
    let bytes = hex::decode(convo_id).map_err(ChatError::generic)?;
    Ok(GroupId::from_slice(&bytes))
}

/// Creates the MLS group the conversation's id names, its state in `cx.kv`.
pub fn create_group<S: ExternalServices>(
    cx: &mut TxContext<'_, S>,
    info: &ConvoMetaInfo,
) -> Result<MlsGroup, ChatError> {
    MlsGroup::new_with_group_id(
        &cx.mls(),
        &cx.services.mls_identity,
        &group_create_config(info),
        group_id_for(cx.convo_id())?,
        cx.services.mls_identity.get_credential(),
    )
    .map_err(|e| ChatError::GroupCreate(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creator_and_joiner_configs_match() {
        assert_eq!(
            group_create_config(&ConvoMetaInfo::new("", "")).join_config(),
            &group_join_config()
        );
    }
}
