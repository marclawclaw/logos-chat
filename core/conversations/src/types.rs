use std::fmt::Debug;

use serde::{Deserialize, Serialize};

use crate::identity::ParticipantId;
use crate::proto::{self, Message};

// Public type definitions

// This struct represents Outbound data.
// It wraps an encoded payload with a delivery address, so it can be handled by the delivery service.
#[derive(Clone, Serialize, Deserialize)]
pub struct AddressedEnvelope {
    pub delivery_address: String,
    pub data: Vec<u8>,
}

impl AddressedEnvelope {
    pub fn new(
        delivery_address: String,
        convo_id: String,
        payload: impl Into<proto::Bytes>,
    ) -> Self {
        let envelope = proto::EnvelopeV1 {
            // TODO: conversation_id should be obscured
            conversation_hint: convo_id,
            salt: 0,
            payload: payload.into(),
        };

        AddressedEnvelope {
            delivery_address,
            data: envelope.encode_to_vec(),
        }
    }
}

impl Debug for AddressedEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let data = &self.data;
        let hex = if data.len() <= 8 {
            hex::encode(data)
        } else {
            format!(
                "{}..{}",
                hex::encode(&data[..4]),
                hex::encode(&data[data.len() - 4..])
            )
        };

        f.debug_struct("AddressedEnvelope")
            .field("addr", &self.delivery_address)
            .field("data", &hex)
            .finish()
    }
}

/// Names a payload on the delivery network, so any client's delivery service can fetch it again.
/// Opaque to chat, which only keeps it and hands it back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryMsgId(Vec<u8>);

impl DeliveryMsgId {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl From<Vec<u8>> for DeliveryMsgId {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

/// What the delivery service knows of a payload it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryInfo {
    pub delivery_msg_id: DeliveryMsgId,
}

/// What `publish` returns of the payload's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishedId {
    /// The payload's id.
    Known(DeliveryMsgId),
    /// The service learns the id later and reports it under this receipt, which the client passes
    /// to [`Core::handle_delivery_report`](crate::Core::handle_delivery_report).
    Pending(PublishReceipt),
    /// The service never learns the id.
    Unknown,
}

/// The delivery service's own name for a payload it published. Opaque to chat, which only keeps
/// the payload's message under it until the service reports the id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublishReceipt(Vec<u8>);

impl From<Vec<u8>> for PublishReceipt {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

// Internal type Definitions

// Used by Conversations to attach addresses to outbound encrypted payloads
pub struct AddressedEncryptedPayload {
    pub delivery_address: String,
    pub data: proto::EncryptedPayload,
}

impl AddressedEncryptedPayload {
    // Wrap in an envelope and prepare for transmission
    pub fn into_envelope(self, convo_id: String) -> AddressedEnvelope {
        AddressedEnvelope::new(self.delivery_address, convo_id, self.data.encode_to_vec())
    }
}

#[derive(Debug)]
pub struct ConvoMetadata {
    pub name: String,
    pub desc: String,
}

/// Who may add people to a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvitePolicy {
    Everyone,
    Admins,
}

/// What a participant may do in a group. Admins remove people, change the group's name,
/// description and invite policy, and pick the admins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Admin,
    Member,
}

/// A group's roles, as they stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRoles {
    /// The admins who are in the group. Everybody in it, when the group has no roles or the last
    /// of its admins is gone.
    pub admins: Vec<ParticipantId>,
    pub invite_policy: InvitePolicy,
    /// Whether every member's client refuses a change its author had no right to make. `false`
    /// while someone is in the group whose client knows no roles: that client can still make any
    /// change, and the group follows it rather than split.
    pub is_enforced: bool,
}

impl GroupRoles {
    pub fn role_of(&self, participant: &ParticipantId) -> Role {
        if self.admins.contains(participant) {
            Role::Admin
        } else {
            Role::Member
        }
    }
}

/// A change to a group's details, made for everybody in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupChange {
    Metadata {
        name: String,
        desc: String,
    },
    Role {
        participant: ParticipantId,
        role: Role,
    },
    InvitePolicy(InvitePolicy),
}

/// Why a change did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeFailure {
    /// This client is no admin any more.
    NotAnAdmin,
    /// The participant the change names left the group.
    NotAGroupMember,
    /// The group would be left with no admin.
    LastAdmin,
    /// This client is no longer in the group.
    Closed,
    Other(String),
}

impl std::fmt::Display for ChangeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotAnAdmin => "only an admin can do that",
            Self::NotAGroupMember => "they are no longer in the group",
            Self::LastAdmin => "the group needs another admin first",
            Self::Closed => "you are no longer in the group",
            Self::Other(reason) => reason,
        })
    }
}

/// Named values a conversation reports about itself for debugging. Each conversation kind picks
/// its names.
pub type DebugData = serde_json::Map<String, serde_json::Value>;
