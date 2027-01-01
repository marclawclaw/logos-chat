/// Service traits define the functionality which must be externally supplied by
/// platform clients. Platforms can alter the behaviour of the chat core by supplying
/// different implementations.
use std::{
    fmt::{Debug, Display},
    time::Duration,
};

use crypto::Ed25519Signature;

use crate::identity::{ParticipantId, SignerKey, SignerRef};
use crate::types::{DeliveryMsgId, PublishedId};
use crate::{ConversationId, types::AddressedEnvelope};

/// What chat needs from whatever holds this installation's own identity.
pub trait IdentityProvider {
    fn signer_key(&self) -> SignerRef<'_>;
    fn participant_id(&self) -> ParticipantId;

    // A display name is not guaranteed to be consistent. Use it only to give
    // the account a more readable identifier.
    fn display_name(&self) -> String;
    fn sign(&self, payload: &[u8]) -> Ed25519Signature;
}

/// A Delivery service is responsible for payload transport.
/// This interface allows Conversations to send payloads on the wire as well as
/// register interest in delivery_addresses. Client implementations are responsible
/// for providing the inbound payloads to Core::handle_payload.
pub trait DeliveryService: Debug {
    type Error: Display + Debug;
    /// Returns the payload's id, or the receipt the service reports it under once it learns it, if
    /// it ever does.
    fn publish(&mut self, envelope: AddressedEnvelope) -> Result<PublishedId, Self::Error>;
    fn subscribe(&mut self, delivery_address: &str) -> Result<(), Self::Error>;
    /// Stops delivering what is published on `delivery_address`, when the client is done with it.
    /// A service that can't may ignore this, and so goes on carrying payloads nobody reads.
    fn unsubscribe(&mut self, _delivery_address: &str) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Asks for the payloads on `delivery_address` that `delivery_msg_ids` name, and returns before
    /// they arrive: a store answers over the network, and Core calls this while handling another
    /// payload. They come later, through Core::handle_payload like any inbound payload.
    fn fetch_messages(
        &mut self,
        delivery_address: &str,
        delivery_msg_ids: &[DeliveryMsgId],
    ) -> Result<(), Self::Error>;
}

/// Manages key bundle storage for MLS group creation/addition while contacts are
/// offline.
///
/// Implement this to provide a contact registry — each participant publishes their key package
/// on registration; others fetch it to initiate a conversation.
///
/// `register` receives an [`IdentityProvider`] (not just a name) so
/// implementations that need to authenticate the submission — e.g. a network
/// service that verifies the bundle is signed by the correct account — can
/// sign or attest with the caller's key material.
pub trait RegistrationService: Debug {
    type Error: Display + Debug;
    fn register(
        &mut self,
        identity: &dyn IdentityProvider,
        key_bundle: Vec<u8>,
    ) -> Result<(), Self::Error>;
    fn retrieve(&self, device_id: &str) -> Result<Option<Vec<u8>>, Self::Error>;
}

/// Read-only view of a contact registry. Not part of the public API.
/// Satisfied automatically by any `RegistrationService` implementation.
pub trait KeyPackageProvider: Debug {
    type Error: Display + Debug;
    fn retrieve(&self, device_id: &str) -> Result<Option<Vec<u8>>, Self::Error>;
}

impl<T: RegistrationService> KeyPackageProvider for T {
    type Error = T::Error;
    fn retrieve(&self, device_id: &str) -> Result<Option<Vec<u8>>, Self::Error> {
        RegistrationService::retrieve(self, device_id)
    }
}

pub trait WakeupService: Debug {
    fn wakeup_in(&mut self, duration: Duration, convo_id: ConversationId);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthResult {
    Valid,
    Revoked,
    Invalid,
}

/// Checks other participants' identities.
pub trait AuthService: Debug {
    type Error: Display + Debug;
    fn validate_signer(
        &self,
        signer_key: SignerKey,
        participant_id: ParticipantId,
    ) -> Result<AuthResult, Self::Error>;

    fn signers_for_participant(&self, ident: &ParticipantId)
    -> Result<Vec<SignerKey>, Self::Error>;

    /// [`Self::signers_for_participant`], as last heard. Asked every minute for everybody in a
    /// group, so a service that has to fetch the answer should hold on to it for a while.
    fn known_signers(&self, ident: &ParticipantId) -> Result<Vec<SignerKey>, Self::Error> {
        self.signers_for_participant(ident)
    }

    /// What `ident` itself published that names its signers, for somebody who can't ask us. `None`
    /// if there is nothing we could show.
    fn endorsement(&self, _ident: &ParticipantId) -> Option<Vec<u8>> {
        None
    }

    /// Whether `endorsement` is `ident`'s own word that `signer` acts for it.
    ///
    /// Everybody has to come to the same answer, at any time and without asking anyone, or a group
    /// splits over it. So it says nothing of a later revocation.
    fn is_endorsed_in(
        &self,
        _endorsement: &[u8],
        _ident: &ParticipantId,
        _signer: SignerRef,
    ) -> bool {
        false
    }
}
