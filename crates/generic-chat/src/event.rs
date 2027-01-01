//! Application-facing chat events.
//!
//! Each variant of [`Event`] describes one observable thing the application
//! cares about: a new conversation has appeared, a message was decrypted on
//! an existing one, and so on. The enum is `#[non_exhaustive]` so new
//! variants can be added without breaking exhaustive matches in dependent
//! crates.

use std::sync::Arc;

use libchat::{ChangeFailure, ConversationClass, ConvoStatus, SignerKey};
use logos_account::AccountAddr;

use crate::{AuthenticatedSigner, GroupChange};

/// A discrete chat event.
///
/// `MessageReceived` is much the largest variant, nearly all of it the
/// `AccountAddr` inside its [`AuthenticatedSigner`]. Boxing the sender would
/// buy back the bytes at the cost of a heap hop and a `Box` in the public
/// match, on the one variant an application handles most; events are moved
/// once down a channel, so the copy is not worth that. Revisit here, not at
/// the call sites, if the enum grows another large variant.
#[allow(clippy::large_enum_variant)]
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Event {
    /// A new conversation has appeared.
    ConversationStarted {
        convo_id: Arc<str>,
        class: ConversationClass,
    },
    /// User content arrived on an existing conversation.
    ///
    /// `content` is the body exactly as the sender produced it. Interpreting it
    /// is the application's concern — the `message-types` extension is one such
    /// format — so a consumer carrying its own is never forced through ours.
    #[non_exhaustive]
    MessageReceived {
        convo_id: Arc<str>,
        content: Vec<u8>,
        sender: AuthenticatedSigner,
        /// Cross-peer id of this message; reply to it by naming this id.
        message_id: String,
    },

    MessageAcked {
        convo_id: Arc<str>,
        message_id: String,
        acked_by: SignerKey,
    },
    /// The network took a message this client sent. Says nothing of who has it. Only a transport
    /// that learns this reports it, and it comes again when the message goes out again.
    MessageSent {
        convo_id: Arc<str>,
        message_id: String,
    },
    /// The transport gave up on a message this client sent. Try again with
    /// [`ChatClient::resend_message`](crate::ChatClient::resend_message). A GroupV3 or DirectV2
    /// conversation also tries again by itself for a while: a [`Self::MessageSent`] or
    /// [`Self::MessageDelivered`] may still follow.
    MessageFailed {
        convo_id: Arc<str>,
        message_id: String,
        /// The transport's reason, if it gave one.
        reason: Option<String>,
    },
    /// At least one other signer has received a message this client sent.
    MessageDelivered {
        convo_id: Arc<str>,
        message_id: String,
    },
    /// A message this client never received, revealed by the causal history of
    /// one that did arrive. Detection only — nothing is fetched or replayed,
    /// and the gap is reported once.
    ///
    /// `sender_hint` is self-asserted, so it names a signer, not an
    /// [`AuthenticatedSigner`].
    MessageMissing {
        convo_id: Arc<str>,
        message_id: String,
        sender_hint: SignerKey,
    },
    /// A step a GroupV3 message took through SDS, for debugging.
    #[cfg(feature = "debug-data")]
    Debug {
        convo_id: Arc<str>,
        event: libchat::DebugEvent,
    },
    /// A commit changed a conversation's membership.
    ConversationMembersChanged {
        convo_id: Arc<str>,
    },
    /// A group's name, description, admins or invite policy changed, whoever changed it. Read them
    /// again with [`ChatClient::group_metadata`](crate::ChatClient::group_metadata) and
    /// [`ChatClient::group_roles`](crate::ChatClient::group_roles).
    ConversationDetailsChanged {
        convo_id: Arc<str>,
    },
    /// A change this client asked for is made.
    GroupChangeMade {
        convo_id: Arc<str>,
        change: GroupChange,
    },
    /// A change this client asked for was not made, and will not be.
    GroupChangeFailed {
        convo_id: Arc<str>,
        change: GroupChange,
        reason: ChangeFailure,
    },
    /// Another member's change won over this client's invite, so these accounts were not added.
    /// Nothing invites them again: call
    /// [`ChatClient::add_group_participants`](crate::ChatClient::add_group_participants).
    InviteLost {
        convo_id: Arc<str>,
        accounts: Vec<AccountAddr>,
    },
    /// A conversation's [`ConvoStatus`] changed. On [`ConvoStatus::NeedsRepair`]
    /// this member can no longer read part of the group; ask to be re-added with
    /// [`ChatClient::request_readd`](crate::ChatClient::request_readd). On [`ConvoStatus::Closed`]
    /// this account left or was removed, see
    /// [`ChatClient::has_left`](crate::ChatClient::has_left). A closed conversation is reported
    /// again each time the client opens.
    ConversationStatusChanged {
        convo_id: Arc<str>,
        status: ConvoStatus,
    },
    /// The group is readable again, from the commit that added this member
    /// back on: a re-add it asked for landed, or somebody invited it to a group
    /// it had left or been removed from. Messages sent meanwhile, or on the
    /// other branch, are not recovered.
    ConversationRejoined {
        convo_id: Arc<str>,
    },
    InboundError {
        message: String,
    },
}
