//! What a caller sees and changes of a group: its details, its roles, and who may invite.

use libchat::{InvitePolicy, Role};
use logos_account::AccountAddr;

use crate::client::GroupMetadata;
use crate::errors::ClientError;
use crate::members::{account_id, account_of};

/// A group's roles, as they stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRoles {
    /// The admins who are in the group. Everybody in it, when the group has no roles or the last
    /// of its admins is gone.
    pub admins: Vec<AccountAddr>,
    pub invite_policy: InvitePolicy,
    /// Whether every member's client refuses a change its author had no right to make. `false`
    /// while someone is in the group whose client knows no roles: that client can still make any
    /// change, and the group follows it rather than split.
    pub is_enforced: bool,
}

impl GroupRoles {
    pub fn role_of(&self, account: &AccountAddr) -> Role {
        if self.admins.contains(account) {
            Role::Admin
        } else {
            Role::Member
        }
    }
}

impl TryFrom<libchat::GroupRoles> for GroupRoles {
    type Error = ClientError;

    fn try_from(roles: libchat::GroupRoles) -> Result<Self, Self::Error> {
        Ok(Self {
            admins: roles
                .admins
                .iter()
                .map(account_of)
                .collect::<Result<_, _>>()?,
            invite_policy: roles.invite_policy,
            is_enforced: roles.is_enforced,
        })
    }
}

/// A change to a group, made for everybody in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupChange {
    Metadata(GroupMetadata),
    Role { account: AccountAddr, role: Role },
    InvitePolicy(InvitePolicy),
}

impl From<GroupChange> for libchat::GroupChange {
    fn from(change: GroupChange) -> Self {
        match change {
            GroupChange::Metadata(GroupMetadata { name, desc }) => Self::Metadata { name, desc },
            GroupChange::Role { account, role } => Self::Role {
                participant: account_id(&account),
                role,
            },
            GroupChange::InvitePolicy(policy) => Self::InvitePolicy(policy),
        }
    }
}

impl TryFrom<libchat::GroupChange> for GroupChange {
    type Error = ClientError;

    fn try_from(change: libchat::GroupChange) -> Result<Self, Self::Error> {
        Ok(match change {
            libchat::GroupChange::Metadata { name, desc } => {
                Self::Metadata(GroupMetadata { name, desc })
            }
            libchat::GroupChange::Role { participant, role } => Self::Role {
                account: account_of(&participant)?,
                role,
            },
            libchat::GroupChange::InvitePolicy(policy) => Self::InvitePolicy(policy),
        })
    }
}
