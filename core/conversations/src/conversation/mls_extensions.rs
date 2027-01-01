use openmls::{
    extensions::ExtensionType,
    prelude::{
        Capabilities, ProposalType,
        tls_codec::{Deserialize, Error as TlsError, Serialize, Size, VLByteSlice, VLBytes},
    },
};
use std::collections::BTreeSet;
use std::io::{Read, Write};

use crate::identity::ParticipantId;
use crate::types::{ConvoMetadata, InvitePolicy};

/// MLS extension type carrying our [`ConvoMetadata`]. In the private-use
/// range (0xF000–0xFFFF) reserved by RFC 9420 for non-registered extensions.
pub const GROUP_METADATA_EXTENSION_TYPE: u16 = 0xFF01;

/// GroupInfo extension carrying the SDS reliability keys a GroupV3 joiner cannot derive. Private
/// use, like [`GROUP_METADATA_EXTENSION_TYPE`].
pub const SDS_KEYS_EXTENSION_TYPE: u16 = 0xFF02;

/// MLS proposal type carrying what lets a member who is no admin remove another: the other's own
/// signed request. Private use, like [`GROUP_METADATA_EXTENSION_TYPE`].
///
/// A leaf that lists it as a capability belongs to a client that holds commits to the group's
/// roles. The roles bind a group only while every leaf does, or members would split over a commit
/// some of them refuse.
pub const ROLES_PROPOSAL_TYPE: u16 = 0xFF03;

/// A leaf that lists this proposal type belongs to a client that lets any member add another
/// installation of a seated account, with the account's own word for it. Nobody sends a proposal of
/// this type: the word travels in one of [`ROLES_PROPOSAL_TYPE`]. Like the roles, it counts only
/// while every leaf lists it.
pub const DEVICES_PROPOSAL_TYPE: u16 = 0xFF04;

/// The proposals of our own that this client's leaves list.
pub fn known_proposals() -> [ProposalType; 2] {
    [ROLES_PROPOSAL_TYPE, DEVICES_PROPOSAL_TYPE].map(ProposalType::Custom)
}

pub fn capabilities_with_group_metadata() -> Capabilities {
    Capabilities::new(
        None, // default protocol versions
        None, // default ciphersuites
        Some(&[ExtensionType::Unknown(GROUP_METADATA_EXTENSION_TYPE)]),
        Some(&known_proposals()),
        None, // default credential types
    )
}

/// Wire-format version of [`ConvoMetaInfo`], encoded as a `u16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
enum ConvoMetaInfoVersion {
    V1 = 1,
}

impl TryFrom<u16> for ConvoMetaInfoVersion {
    type Error = TlsError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::V1),
            other => Err(TlsError::DecodingError(format!(
                "unknown ConvoMetaInfo version {other}"
            ))),
        }
    }
}

/// Who may do what in a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roles {
    /// The participants who are admins, every installation of theirs included. One who holds no
    /// seat counts for nothing.
    pub admins: BTreeSet<ParticipantId>,
    pub invite_policy: InvitePolicy,
}

/// What [`GROUP_METADATA_EXTENSION_TYPE`] carries.
///
/// `roles` follow `desc`, where a client that doesn't know them reads no further. An extension of
/// their own would shut that client out: MLS admits a leaf only if it lists every extension the
/// group uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvoMetaInfo {
    version: ConvoMetaInfoVersion,
    pub name: String,
    pub desc: String,
    /// `None` in a group made without roles, and in one whose roles this client can't read.
    pub roles: Option<Roles>,
}

impl ConvoMetaInfo {
    pub fn new(name: impl Into<String>, desc: impl Into<String>) -> Self {
        Self {
            version: ConvoMetaInfoVersion::V1,
            name: name.into(),
            desc: desc.into(),
            roles: None,
        }
    }

    pub fn with_roles(mut self, roles: Option<Roles>) -> Self {
        self.roles = roles;
        self
    }

    pub fn to_extension_bytes(&self) -> Vec<u8> {
        // TLS presentation-language encoding — matches the MLS stack's wire
        // format. Writing to a Vec is infallible; the only error path is a
        // field exceeding tls_codec's ~1 GiB length cap, unreachable here.
        self.tls_serialize_detached()
            .expect("ConvoMetaInfo serialization to Vec is infallible")
    }

    pub fn from_extension_bytes(bytes: &[u8]) -> Result<Self, TlsError> {
        Self::tls_deserialize(&mut &bytes[..])
    }
}

// Each field is encoded as a variable-length opaque (`opaque <V>`); `Signer`
// and `String` aren't `tls_codec` types, so we encode/decode their UTF-8 bytes.
impl Size for ConvoMetaInfo {
    fn tls_serialized_len(&self) -> usize {
        (self.version as u16).tls_serialized_len()
            + VLByteSlice(self.name.as_bytes()).tls_serialized_len()
            + VLByteSlice(self.desc.as_bytes()).tls_serialized_len()
            + self.roles.as_ref().map_or(0, Size::tls_serialized_len)
    }
}

impl Serialize for ConvoMetaInfo {
    fn tls_serialize<W: Write>(&self, writer: &mut W) -> Result<usize, TlsError> {
        let mut written = (self.version as u16).tls_serialize(writer)?;
        written += VLByteSlice(self.name.as_bytes()).tls_serialize(writer)?;
        written += VLByteSlice(self.desc.as_bytes()).tls_serialize(writer)?;
        if let Some(roles) = &self.roles {
            written += roles.tls_serialize(writer)?;
        }
        Ok(written)
    }
}

impl Deserialize for ConvoMetaInfo {
    fn tls_deserialize<R: Read>(bytes: &mut R) -> Result<Self, TlsError> {
        let version = ConvoMetaInfoVersion::try_from(u16::tls_deserialize(bytes)?)?;
        let name = vl_string(bytes)?;
        let desc = vl_string(bytes)?;
        Ok(Self {
            version,
            name,
            desc,
            roles: Roles::tls_deserialize(bytes).ok(),
        })
    }
}

impl Roles {
    /// The admins one after the other, each with its length.
    fn encoded_admins(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for admin in &self.admins {
            VLByteSlice(admin.as_bytes())
                .tls_serialize(&mut out)
                .expect("writing to a Vec is infallible");
        }
        out
    }
}

// The invite policy as a byte, then the admins as a length-prefixed list.
impl Size for Roles {
    fn tls_serialized_len(&self) -> usize {
        1 + VLByteSlice(&self.encoded_admins()).tls_serialized_len()
    }
}

impl Serialize for Roles {
    fn tls_serialize<W: Write>(&self, writer: &mut W) -> Result<usize, TlsError> {
        let policy: u8 = match self.invite_policy {
            InvitePolicy::Everyone => 0,
            InvitePolicy::Admins => 1,
        };
        let written = policy.tls_serialize(writer)?;
        Ok(written + VLByteSlice(&self.encoded_admins()).tls_serialize(writer)?)
    }
}

impl Deserialize for Roles {
    fn tls_deserialize<R: Read>(bytes: &mut R) -> Result<Self, TlsError> {
        let invite_policy = match u8::tls_deserialize(bytes)? {
            0 => InvitePolicy::Everyone,
            1 => InvitePolicy::Admins,
            other => {
                return Err(TlsError::DecodingError(format!(
                    "unknown invite policy {other}"
                )));
            }
        };
        let list: Vec<u8> = VLBytes::tls_deserialize(bytes)?.into();
        let mut rest = list.as_slice();
        let mut admins = BTreeSet::new();
        while !rest.is_empty() {
            let admin: Vec<u8> = VLBytes::tls_deserialize(&mut rest)?.into();
            admins.insert(ParticipantId::from(admin.as_slice()));
        }
        Ok(Self {
            admins,
            invite_policy,
        })
    }
}

fn vl_string<R: Read>(bytes: &mut R) -> Result<String, TlsError> {
    let raw = VLBytes::tls_deserialize(bytes)?;
    String::from_utf8(raw.into())
        .map_err(|_| TlsError::DecodingError("invalid utf-8 in ConvoMetaInfo".into()))
}

impl From<ConvoMetaInfo> for ConvoMetadata {
    fn from(value: ConvoMetaInfo) -> Self {
        Self {
            name: value.name,
            desc: value.desc,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_roles() -> ConvoMetaInfo {
        let admins = [b"saro".as_slice(), b"raya"].map(ParticipantId::from);
        ConvoMetaInfo::new("weekend", "trip planning").with_roles(Some(Roles {
            admins: admins.into(),
            invite_policy: InvitePolicy::Admins,
        }))
    }

    #[test]
    fn roles_read_back() {
        let info = with_roles();
        let bytes = info.to_extension_bytes();
        assert_eq!(ConvoMetaInfo::from_extension_bytes(&bytes).unwrap(), info);
    }

    /// A client without roles reads a version, a name and a description, and leaves the rest.
    #[test]
    fn a_client_without_roles_reads_the_name() {
        let bytes = with_roles().to_extension_bytes();
        let plain = ConvoMetaInfo::new("weekend", "trip planning").to_extension_bytes();
        assert_eq!(bytes[..plain.len()], plain);
        assert!(bytes.len() > plain.len());
        assert_eq!(
            ConvoMetaInfo::from_extension_bytes(&plain).unwrap().roles,
            None
        );
    }

    #[test]
    fn roles_that_do_not_read_count_as_none() {
        let mut bytes = ConvoMetaInfo::new("weekend", "").to_extension_bytes();
        bytes.extend([7, 0]);
        let info = ConvoMetaInfo::from_extension_bytes(&bytes).unwrap();
        assert_eq!((info.name.as_str(), info.roles), ("weekend", None));
    }
}
