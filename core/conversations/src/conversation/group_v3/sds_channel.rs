use std::collections::{HashMap, HashSet};
use std::time::Duration;

use openmls::group::MlsGroup;
use sds::{
    Channel, ChannelState, Config, Event, Header, IgnoreReason, InMemoryStorage, LossReason,
    PendingSend, SDSRecord, StartPoint, Storage as _,
};
use tracing::{debug, warn};

use crate::conversation::ConversationId;
use crate::errors::SendError;
use crate::kv::ScopedKvStore;
use crate::service_context::ServiceContext;
use crate::tracked_delivery::{Reported, TrackedMessage};
use crate::{
    ChatError, DeliveryInfo, DeliveryMsgId, DeliveryService as _, ExternalServices,
    IdentityProvider as _, Observation,
};

use super::payloads::{EncryptedSdsMessage, GroupV3Packet, ReceivedGroupV3Packet, message_id_for};
use super::sds_fs::ReliabilityKeys;
use super::sds_store::{self, ScopedLog};
use super::send::Outgoing;
use super::{debug_events, delivery_address_from_id};

pub(super) const SDS_TICK_INTERVAL: Duration = Duration::from_secs(1);

/// How long a message waits for the ones its history names.
const DEPENDENCY_TIMEOUT: Duration = Duration::from_secs(600);

/// The longest delivery id kept as a retrieval hint, so a full header still encrypts under
/// `MAX_ENCRYPTED_HEADER_LEN`. A message without a hint can't be fetched: a member missing it waits
/// for the sender's resend, or goes on without it after [`DEPENDENCY_TIMEOUT`].
const MAX_RETRIEVAL_HINT_LEN: usize = 256;

/// The longest MLS group id we join. Every encrypted header carries it, hex-encoded, as the SDS
/// channel id; ours are 16 bytes.
pub(super) const MAX_GROUP_ID_LEN: usize = 32;

/// GroupV3's packets over SDS: orders, resends and fetches them, and hands back what SDS sends.
pub(super) struct SdsChannel {
    channel: Channel<ScopedLog>,
    /// The commit that added us, `None` for the group's creator.
    start: Option<StartPoint>,
    convo_id: ConversationId,
    keys: ReliabilityKeys,
    /// Each of our messages that may still be sent again, by SDS or by the app. Dropped once SDS
    /// reports it acknowledged, or somebody confirms it after SDS gave up on it.
    sent: HashMap<String, SentMessage>,
    /// What we are to confirm, as its author sent it again.
    unconfirmed: Option<Unconfirmed>,
}

/// SDS confirms what was received with the next message or sync, and it syncs only once the
/// channel is quiet. An author who writes on, or sends again what nobody confirmed, keeps it from
/// being quiet. So a copy is answered with a sync soon, unless another member is first.
struct Unconfirmed {
    /// The messages, each with its author.
    messages: HashMap<String, String>,
    due_ms: u64,
}

/// The longest wait before a copy is answered. Each member waits a random part of it, so that
/// not all of a group answer.
const CONFIRM_WITHIN_MS: u64 = 5_000;

/// A message as first sent, so a resend keeps the key of the epoch it was sent in.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SentMessage {
    pub(super) message: EncryptedSdsMessage,
    /// The epoch its members can read it in. `None` if it was stored before this was kept.
    pub(super) epoch: Option<u64>,
    /// Whether the app knows it, as it does content and not a commit.
    pub(super) is_content: bool,
    /// When SDS stopped resending it, no one having acknowledged it.
    pub(super) given_up_ms: Option<u64>,
}

/// Messages kept after SDS gave up on them, for the app to send again and for whoever was away to
/// confirm.
const MAX_GIVEN_UP: usize = 64;

/// What a receive or a tick changed, for GroupV3 to act on.
#[derive(Default)]
pub(super) struct SdsOutput {
    /// The packet a receive took in, whether SDS released or buffered it.
    pub(super) arrived: Option<TimestampedPayload>,
    /// Messages SDS released, in order.
    pub(super) released: Vec<ReceivedGroupV3Packet>,
    /// Messages SDS sends: resends, repairs and syncs.
    pub(super) outgoing: Vec<Outgoing>,
    pub(super) observations: Vec<Observation>,
}

/// A packet as it arrived, and the SDS timestamp its sender gave it.
pub(super) struct TimestampedPayload {
    pub(super) received: ReceivedGroupV3Packet,
    pub(super) lamport_timestamp: u64,
}

impl SdsChannel {
    pub(super) fn new<S: ExternalServices>(
        cx: &ServiceContext<S>,
        convo_id: &str,
        start: Option<StartPoint>,
        keys: ReliabilityKeys,
    ) -> Result<Self, ChatError> {
        let config = Self::config(cx, convo_id, start.clone());
        Ok(Self {
            channel: Channel::with_storage(config, ScopedLog::default())
                .map_err(ChatError::generic)?,
            start,
            convo_id: convo_id.to_owned(),
            keys,
            sent: HashMap::new(),
            unconfirmed: None,
        })
    }

    /// The channel [`Self::store`] last wrote into the group's scope. Each message it holds back
    /// waits the whole dependency timeout again: time spent closed is no wait, and SDS would drop
    /// it on the first tick.
    pub(super) fn load<S: ExternalServices>(
        cx: &ServiceContext<S>,
        kv: ScopedKvStore<'_>,
        convo_id: &str,
    ) -> Result<Self, ChatError> {
        let (start, mut state) = sds_store::load_channel(kv)?;
        for delivery in &mut state.pending_deliveries {
            delivery.received_at_ms = now_ms(cx);
        }
        let config = Self::config(cx, convo_id, start.clone());
        Ok(Self {
            channel: Channel::restore(config, ScopedLog::load(kv)?, state)
                .map_err(ChatError::generic)?,
            start,
            convo_id: convo_id.to_owned(),
            keys: sds_store::load_keys(kv)?,
            sent: sds_store::load_sent(kv)?,
            unconfirmed: None,
        })
    }

    fn config<S: ExternalServices>(
        cx: &ServiceContext<S>,
        convo_id: &str,
        start: Option<StartPoint>,
    ) -> Config {
        // The signer, not the account: two installations of one account would drop each other's
        // messages as their own.
        let mut config = Config::new(cx.mls_identity.signer_key().to_string(), convo_id);
        config.repair = None;
        config.dependency_timeout_ms = DEPENDENCY_TIMEOUT.as_millis() as u64;
        config.start = start;
        config
    }

    /// Writes the channel into the group's scope: the log entries that changed, and the rest
    /// whole.
    pub(super) fn store(&mut self, kv: ScopedKvStore<'_>) -> Result<(), ChatError> {
        self.channel.storage_mut().store(kv)?;
        sds_store::store_channel(kv, self.start.as_ref(), self.channel.state())?;
        sds_store::store_keys(kv, &self.keys)?;
        sds_store::store_sent(kv, &self.sent)
    }

    /// Moves the reliability keys to `group`'s epoch. Call once per merged commit.
    pub(super) fn advance_keys<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        group: &MlsGroup,
    ) {
        if let Err(e) = self.keys.advance(group, &cx.crypto) {
            warn!(convo = %self.convo_id, error = %e, "failed to advance the sds reliability keys");
        }
    }

    /// The GroupInfo extension a Welcome into `group`'s next epoch carries.
    pub(super) fn joiner_keys_extension(
        &self,
        group: &MlsGroup,
    ) -> Result<openmls::extensions::Extension, ChatError> {
        self.keys
            .joiner_extension(group.epoch().as_u64())
            .map_err(ChatError::generic)
    }

    /// Logs `packet`, and returns its place in the channel and the message to publish. An error
    /// means it will not reach anyone: SDS did not log it, or its header could not be encrypted.
    pub(super) fn send<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        packet: GroupV3Packet,
        epoch: u64,
        is_content: bool,
    ) -> Result<(StartPoint, Outgoing), SendError> {
        let record = self
            .channel
            .send(packet.into_outgoing_message(), now_ms(cx))?;
        // It names what we have, as a sync does.
        self.unconfirmed = None;
        let start = StartPoint {
            message_id: record.header.message_id.clone(),
            // `Channel::send` always stamps the header.
            lamport_timestamp: record.header.lamport_timestamp.unwrap_or_default(),
        };
        let message_id = record.header.message_id.clone();
        let message = EncryptedSdsMessage::encrypt(record, &self.keys)
            .map_err(|e| SendError::EncryptHeader(e.to_string()))?;
        self.sent.insert(
            message_id.clone(),
            SentMessage {
                message: message.clone(),
                epoch: Some(epoch),
                is_content,
                given_up_ms: None,
            },
        );
        let reported = if is_content {
            Reported::Always
        } else {
            Reported::Never
        };
        Ok((start, Outgoing::Logged(message_id, message, reported)))
    }

    /// The content we sent in `epoch` under `message_id`, to publish again. SDS, if it had given
    /// up on it, resends it again until someone acknowledges it.
    pub(super) fn resend<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        message_id: &str,
        epoch: u64,
    ) -> Result<Outgoing, ChatError> {
        let sent = self
            .sent
            .get_mut(message_id)
            .filter(|sent| sent.is_content && sent.epoch == Some(epoch))
            .ok_or_else(|| ChatError::CannotResend(message_id.to_owned()))?;
        let message = sent.message.clone();
        if sent.given_up_ms.take().is_some() {
            let record = message
                .clone()
                .decrypt(&self.keys)
                .map_err(ChatError::generic)?;
            self.track_again(cx, record)?;
        }
        Ok(Outgoing::Logged(
            message_id.to_owned(),
            message,
            Reported::Always,
        ))
    }

    /// Has SDS resend `record`, which it gave up on.
    fn track_again<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        record: SDSRecord,
    ) -> Result<(), ChatError> {
        let send = pending_send(record, now_ms(cx));
        self.change_pending_sends(cx, |pending| pending.push(send))
    }

    /// Changes what SDS resends, which it takes only with its whole state.
    fn change_pending_sends<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        change: impl FnOnce(&mut Vec<PendingSend>),
    ) -> Result<(), ChatError> {
        let mut state = self.channel.state();
        change(&mut state.pending_sends);
        let log = std::mem::take(self.channel.storage_mut());
        let config = Self::config(cx, &self.convo_id, self.start.clone());
        self.channel = Channel::restore(config, log, state).map_err(ChatError::generic)?;
        Ok(())
    }

    /// Keeps a message SDS gave up on for the app to send again, and drops the oldest over
    /// [`MAX_GIVEN_UP`].
    fn give_up(&mut self, message_id: &str, now_ms: u64) {
        match self.sent.get_mut(message_id) {
            Some(sent) if sent.is_content => sent.given_up_ms = Some(now_ms),
            _ => {
                self.sent.remove(message_id);
                return;
            }
        }
        let given_up = || {
            self.sent
                .iter()
                .filter_map(|(id, sent)| sent.given_up_ms.map(|at| (at, id)))
        };
        if given_up().count() > MAX_GIVEN_UP
            && let Some(oldest) = given_up().min().map(|(_, id)| id.clone())
        {
            self.sent.remove(&oldest);
        }
    }

    /// Processes an inbout message with SDS.
    /// A message refused based on SDS criterial logs a warning rather tha emitting an error.
    ///
    /// `siblings` are our own account's other installations. That one of them has a message of ours
    /// does not mean that anybody received it, so what they say of ours is passed over.
    pub(super) fn receive<S: ExternalServices>(
        &mut self,
        cx: &mut ServiceContext<S>,
        message: EncryptedSdsMessage,
        delivery_info: Option<&DeliveryInfo>,
        siblings: &[String],
    ) -> Result<SdsOutput, ChatError> {
        let mut output = SdsOutput::default();
        // Not ours to read: an outsider's, or encrypted under a key we never held or dropped.
        let mut record = match message.decrypt(&self.keys) {
            Ok(record) => record,
            Err(e) => {
                debug!(convo = %self.convo_id, error = %e, "dropping an sds message we cannot decrypt");
                return Ok(output);
            }
        };
        // SDS keeps the first record under an id, so a forged one would cause a real message to be dropped.
        if let Some(content) = &record.content
            && message_id_for(content) != record.header.message_id
        {
            warn!(convo = %self.convo_id, "dropping a record whose content does not match its id");
            return Ok(output);
        }
        let from_sibling = siblings.contains(&record.header.sender_id);
        if from_sibling {
            record.header.bloom_filter = None;
            let history = &mut record.header.causal_history;
            history.retain(|entry| !self.sent.contains_key(&entry.message_id));
        }
        // A sync carries no message, so it has no steps to report.
        let message_id = record
            .content
            .is_some()
            .then(|| record.header.message_id.clone());
        output
            .observations
            .extend(debug_events::sds_received(&record, delivery_info));

        let arriving = record
            .content
            .as_ref()
            .and_then(|c| GroupV3Packet::from_sds_content(&record.header.message_id, c).ok());
        let lamport_timestamp = record.header.lamport_timestamp.unwrap_or_default();

        let retrieval_hint = delivery_info.and_then(|info| self.kept_hint(&info.delivery_msg_id));
        if !from_sibling {
            self.note_confirmed(&record.header);
        }
        let header = (!from_sibling && !self.sent.is_empty()).then(|| record.header.clone());
        let author = record.header.sender_id.clone();
        match self.channel.receive(record, retrieval_hint, now_ms(cx)) {
            Ok(events) => {
                output.arrived = arriving.map(|received| TimestampedPayload {
                    received,
                    lamport_timestamp,
                });
                if !from_sibling {
                    self.note_copies(&author, &events, now_ms(cx));
                }
                self.handle_events(cx, events, &mut output);
                if let Some(header) = header {
                    let confirmed = self.confirmed(cx, header)?;
                    let confirmed = confirmed.into_iter().map(Observation::Delivered);
                    output.observations.extend(confirmed);
                }
            }
            // A peer's record SDS refuses is dropped, like a released message that fails.
            Err(e) => {
                warn!(convo = %self.convo_id, error = %e, "sds refused a record");
                output
                    .observations
                    .extend(message_id.and_then(|id| debug_events::sds_ignored_for_error(id, &e)));
            }
        }
        Ok(output)
    }

    /// Remembers to confirm the copies among `events` of what `author` sent.
    fn note_copies(&mut self, author: &str, events: &[Event], now_ms: u64) {
        for event in events {
            let Event::MessageIgnored {
                message_id,
                reason: IgnoreReason::Duplicate,
            } = event
            else {
                continue;
            };
            let unconfirmed = self.unconfirmed.get_or_insert_with(|| Unconfirmed {
                messages: HashMap::new(),
                due_ms: now_ms + rand_0_10::random_range(0..=CONFIRM_WITHIN_MS),
            });
            unconfirmed
                .messages
                .insert(message_id.clone(), author.to_owned());
        }
    }

    /// What another member than its author names needs no confirmation of ours.
    fn note_confirmed(&mut self, header: &Header) {
        let Some(unconfirmed) = &mut self.unconfirmed else {
            return;
        };
        for entry in &header.causal_history {
            if unconfirmed
                .messages
                .get(&entry.message_id)
                .is_some_and(|author| *author != header.sender_id)
            {
                unconfirmed.messages.remove(&entry.message_id);
            }
        }
        if unconfirmed.messages.is_empty() {
            self.unconfirmed = None;
        }
    }

    /// Our messages that a peer's `header` shows it has, though SDS doesn't count them as
    /// acknowledged. Each is returned once, and is not sent again.
    ///
    /// There are two kinds. SDS forgets a message that nobody acknowledged in its last resend, so
    /// that a peer who was away for longer confirms it in vain. And a history names only the last
    /// few messages, while the filter that covers the rest counts for SDS only once two peers sent
    /// it. Here one is enough, if the same peer names a later message of ours: it waited for the
    /// earlier ones before it took that.
    fn confirmed<S: ExternalServices>(
        &mut self,
        cx: &ServiceContext<S>,
        header: Header,
    ) -> Result<Vec<String>, ChatError> {
        let own = cx.mls_identity.signer_key().to_string();
        let log = self.channel.storage_mut();
        let named: HashSet<&str> = header
            .causal_history
            .iter()
            .map(|entry| entry.message_id.as_str())
            .collect();
        let Some(latest) = named
            .iter()
            .filter_map(|id| log.get(id))
            .filter(|entry| entry.sender_id == own)
            .map(|entry| entry.lamport_timestamp)
            .max()
        else {
            return Ok(Vec::new());
        };
        let earlier: Vec<String> = self
            .sent
            .iter()
            .filter(|(_, sent)| sent.is_content)
            .filter_map(|(id, _)| log.get(id))
            .filter(|entry| entry.lamport_timestamp <= latest)
            .map(|entry| entry.message_id)
            .collect();
        if earlier.is_empty() {
            return Ok(Vec::new());
        }
        let mut confirmed: Vec<String> = earlier
            .iter()
            .filter(|id| named.contains(id.as_str()))
            .cloned()
            .collect();
        confirmed.extend(in_filter(
            Self::config(cx, &self.convo_id, None),
            &header,
            earlier
                .into_iter()
                .filter(|id| !named.contains(id.as_str())),
        )?);
        if confirmed.is_empty() {
            return Ok(confirmed);
        }
        self.sent.retain(|id, _| !confirmed.contains(id));
        let pending = self.channel.state().pending_sends;
        if pending
            .iter()
            .any(|send| confirmed.contains(&send.message_id))
        {
            self.change_pending_sends(cx, |pending| {
                pending.retain(|send| !confirmed.contains(&send.message_id));
            })?;
        }
        Ok(confirmed)
    }

    pub(super) fn tick<S: ExternalServices>(&mut self, cx: &mut ServiceContext<S>) -> SdsOutput {
        let now_ms = now_ms(cx);
        if self
            .unconfirmed
            .as_ref()
            .is_some_and(|u| u.due_ms <= now_ms)
        {
            // SDS syncs at the next tick once its state is restored.
            match self.change_pending_sends(cx, |_| ()) {
                Ok(()) => self.unconfirmed = None,
                Err(e) => warn!(convo = %self.convo_id, error = %e, "failed to confirm a message"),
            }
        }
        let events = self.tick_channel(now_ms);
        let mut output = SdsOutput::default();
        self.handle_events(cx, events, &mut output);
        output
    }

    /// SDS drops a message whose causal history stays incomplete for too long. We release it then
    /// instead, without what is missing: a member who joined, or came back from another branch, may
    /// wait for a message that nobody can give them, and everything later waits with it.
    fn tick_channel(&mut self, now_ms: u64) -> Vec<Event> {
        let timeout_ms = DEPENDENCY_TIMEOUT.as_millis() as u64;
        let mut waiting = self.channel.state().pending_deliveries;
        waiting.retain(|delivery| now_ms >= delivery.received_at_ms + timeout_ms);
        waiting.sort_by_key(|delivery| delivery.lamport_timestamp);

        let mut events = self.channel.tick(now_ms, &mut rand_0_10::rng());
        for mut delivery in waiting {
            let message_id = &delivery.record.header.message_id;
            let expired = events.iter().position(|event| {
                matches!(event, Event::Lost { message_id: id, reason: LossReason::Expired }
                    if id == message_id)
            });
            let Some(expired) = expired else {
                continue;
            };
            debug!(convo = %self.convo_id, %message_id, "releasing a message without its history");
            let mut known: HashSet<_> = self.channel.history().into_iter().collect();
            // One that came later still has time to get its own history.
            let held = self.channel.state().pending_deliveries.into_iter();
            known.extend(held.map(|held| held.record.header.message_id));
            let header = &mut delivery.record.header;
            header
                .causal_history
                .retain(|entry| known.contains(&entry.message_id));
            match self
                .channel
                .receive(delivery.record, delivery.retrieval_hint, now_ms)
            {
                Ok(released) => {
                    events.remove(expired);
                    events.extend(released);
                }
                Err(e) => warn!(convo = %self.convo_id, error = %e, "sds refused a held record"),
            }
        }
        events
    }

    /// Keeps the id the delivery service learned for `message_id` as its retrieval hint.
    pub(super) fn handle_delivery_report(
        &mut self,
        message_id: &str,
        info: &DeliveryInfo,
    ) -> Result<(), ChatError> {
        self.keep_retrieval_hint(message_id, &info.delivery_msg_id)
            .map_err(ChatError::generic)
    }

    /// Act on SDS events in order: a released or buffered message, and a message SDS sends, are
    /// handed back. A failure warns and moves on to the next event.
    /// What SDS reports missing is fetched in one ask, once every event is handled.
    fn handle_events<S: ExternalServices>(
        &mut self,
        cx: &mut ServiceContext<S>,
        events: Vec<Event>,
        output: &mut SdsOutput,
    ) {
        let observations = &mut output.observations;
        let mut to_fetch = Vec::new();
        for event in events {
            match event {
                Event::MessageReady {
                    message_id,
                    content,
                    ..
                } => match GroupV3Packet::from_sds_content(&message_id, &content) {
                    Ok(received) => output.released.push(received),
                    Err(e) => {
                        warn!(convo = %self.convo_id, error = %e, "dropping released message");
                        observations.push(debug_events::sds_released(&message_id, &Err(e)));
                    }
                },
                Event::Resend(record) => {
                    observations.push(debug_events::sds_resent(&record));
                    output.outgoing.extend(self.as_first_sent(record));
                }
                // Repair is off. A repaired record would need its first encryption too.
                Event::Repair(record) => output.outgoing.extend(self.as_first_sent(record)),
                // SDS logs no sync message, so it has no hint to keep.
                Event::Sync(record) => match EncryptedSdsMessage::encrypt(record, &self.keys) {
                    Ok(message) => {
                        let env = message.into_envelope(self.convo_id.clone());
                        output.outgoing.push(Outgoing::Plain(env));
                    }
                    Err(e) => {
                        warn!(convo = %self.convo_id, error = %e, "failed to encrypt sds sync");
                    }
                },
                Event::MessageAcknowledged { message_id } => {
                    self.sent.remove(&message_id);
                    observations.push(Observation::Delivered(message_id))
                }
                Event::MessageBuffered {
                    message_id,
                    missing_dependencies,
                    buffered_dependencies,
                    ..
                } => {
                    observations.push(debug_events::sds_buffered(
                        message_id,
                        &missing_dependencies,
                        &buffered_dependencies,
                    ));
                    to_fetch.extend(
                        missing_dependencies
                            .into_iter()
                            .filter_map(|entry| entry.retrieval_hint)
                            .map(DeliveryMsgId::from),
                    );
                }
                // A sync is never buffered, so this is the only report of what it shows missing.
                Event::SyncNamesMissing {
                    missing_dependencies,
                    ..
                } => to_fetch.extend(
                    missing_dependencies
                        .into_iter()
                        .filter_map(|entry| entry.retrieval_hint)
                        .map(DeliveryMsgId::from),
                ),
                Event::MessageIgnored { message_id, reason } => {
                    observations.push(debug_events::sds_ignored(message_id, reason))
                }
                Event::Lost { message_id, reason } => {
                    observations.push(debug_events::sds_lost(message_id, reason))
                }
                Event::SendFailed { message_id } => {
                    self.give_up(&message_id, now_ms(cx));
                    observations.push(debug_events::sds_send_failed(message_id))
                }
            }
        }
        observations.extend(self.fetch_missing(cx, to_fetch));
    }

    /// Asks the delivery service for the payloads `delivery_msg_ids` name. A failure only warns, as
    /// the next report naming them asks again.
    fn fetch_missing<S: ExternalServices>(
        &self,
        cx: &mut ServiceContext<S>,
        delivery_msg_ids: Vec<DeliveryMsgId>,
    ) -> Option<Observation> {
        if delivery_msg_ids.is_empty() {
            return None;
        }
        if let Err(e) = cx
            .ds
            .fetch_messages(&delivery_address_from_id(&self.convo_id), &delivery_msg_ids)
        {
            warn!(convo = %self.convo_id, error = %e, "failed to fetch missing messages");
            return Some(debug_events::sds_fetch_failed(delivery_msg_ids));
        }
        None
    }

    /// `message` with junk for content, its header decrypted and re-encrypted under our key.
    #[cfg(feature = "test-support")]
    pub(super) fn forge_content(
        &self,
        message: EncryptedSdsMessage,
    ) -> Result<crate::AddressedEnvelope, ChatError> {
        let mut record = message.decrypt(&self.keys).map_err(ChatError::generic)?;
        record.content = Some(b"junk".to_vec());
        let message =
            EncryptedSdsMessage::encrypt(record, &self.keys).map_err(ChatError::generic)?;
        Ok(message.into_envelope(self.convo_id.clone()))
    }

    /// A record SDS sends again, exactly as first sent.
    fn as_first_sent(&self, record: SDSRecord) -> Option<Outgoing> {
        let message_id = record.header.message_id;
        let Some(sent) = self.sent.get(&message_id) else {
            warn!(convo = %self.convo_id, %message_id, "no sent copy kept to send again");
            return None;
        };
        let reported = if sent.is_content {
            Reported::Success
        } else {
            Reported::Never
        };
        Some(Outgoing::Logged(message_id, sent.message.clone(), reported))
    }

    /// Publishes a message SDS logged, and gives it the id the delivery service returned as its
    /// retrieval hint, which later histories name it by. An id the service reports later comes
    /// through `handle_delivery_report`.
    pub(super) fn publish_record<S: ExternalServices>(
        &mut self,
        cx: &mut ServiceContext<S>,
        message_id: &str,
        message: EncryptedSdsMessage,
        reported: Reported,
    ) -> Result<(), SendError> {
        let env = message.into_envelope(self.convo_id.clone());
        let tracked = TrackedMessage {
            convo_id: self.convo_id.clone(),
            message_id: message_id.to_owned(),
            reported,
        };
        let published = match cx.ds.publish_tracked(env, tracked.clone()) {
            Ok(published) => published,
            Err(e) => {
                cx.ds.report_failed(tracked, e.to_string());
                return Err(SendError::Delivery(e.to_string()));
            }
        };

        let Some(delivery_msg_id) = published else {
            return Ok(());
        };
        if let Err(e) = self.keep_retrieval_hint(message_id, &delivery_msg_id) {
            warn!(convo = %self.convo_id, error = %e, "failed to keep the retrieval hint");
        }
        Ok(())
    }

    /// Keeps `delivery_msg_id` as `message_id`'s retrieval hint, unless it is too long to keep
    /// every header under the encrypted-header limit.
    fn keep_retrieval_hint(
        &mut self,
        message_id: &str,
        delivery_msg_id: &DeliveryMsgId,
    ) -> Result<(), sds::Error> {
        match self.kept_hint(delivery_msg_id) {
            Some(hint) => self.channel.set_retrieval_hint(message_id, hint),
            None => Ok(()),
        }
    }

    /// `delivery_msg_id` as a retrieval hint, or `None` if it is too long to keep.
    fn kept_hint(&self, delivery_msg_id: &DeliveryMsgId) -> Option<Vec<u8>> {
        let hint = delivery_msg_id.as_bytes();
        if hint.len() > MAX_RETRIEVAL_HINT_LEN {
            warn!(convo = %self.convo_id, len = hint.len(), "not keeping an oversized retrieval hint");
            return None;
        }
        Some(hint.to_vec())
    }
}

/// `record` as SDS keeps what it just sent.
fn pending_send(record: SDSRecord, now_ms: u64) -> PendingSend {
    PendingSend {
        message_id: record.header.message_id.clone(),
        record,
        last_sent_ms: now_ms,
        resend_count: 0,
        bloom_ackers: HashSet::new(),
    }
}

/// Those of `ids` that the filter in `header` holds. SDS reads a filter only for a channel that
/// waits for them, so it gets one that does, and that one peer's filter satisfies.
fn in_filter(
    mut config: Config,
    header: &Header,
    ids: impl Iterator<Item = String>,
) -> Result<Vec<String>, ChatError> {
    config.bloom_acks_required = 1;
    let waiting = |message_id| SDSRecord {
        header: Header {
            message_id,
            ..Default::default()
        },
        content: None,
    };
    let state = ChannelState {
        pending_sends: ids.map(|id| pending_send(waiting(id), 0)).collect(),
        lamport_timestamp: 0,
        bloom_filter_ids: Vec::new(),
        pending_deliveries: Vec::new(),
    };
    let mut channel =
        Channel::restore(config, InMemoryStorage::default(), state).map_err(ChatError::generic)?;
    let sync = SDSRecord {
        header: Header {
            causal_history: Vec::new(),
            ..header.clone()
        },
        content: None,
    };
    let events = channel.receive(sync, None, 0).map_err(ChatError::generic)?;
    let held = events.into_iter().filter_map(|event| match event {
        Event::MessageAcknowledged { message_id } => Some(message_id),
        _ => None,
    });
    Ok(held.collect())
}

fn now_ms<S: ExternalServices>(cx: &ServiceContext<S>) -> u64 {
    cx.clock.now().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use sds::{HistoryEntry, OutgoingMessage};

    use super::*;

    #[test]
    fn a_header_full_of_the_longest_kept_hints_still_encrypts() {
        let long = |c: char| c.to_string().repeat(128);
        let config = Config::new(long('s'), "c".repeat(2 * MAX_GROUP_ID_LEN));
        let entries = config.max_causal_history;
        let mut channel = Channel::new(config).unwrap();
        let mut record = channel
            .send(
                OutgoingMessage {
                    message_id: long('m'),
                    content: b"content".to_vec(),
                    retrieval_hint: None,
                },
                0,
            )
            .unwrap();
        assert!(record.header.bloom_filter.is_some());
        record.header.causal_history = (0..entries)
            .map(|_| HistoryEntry {
                message_id: long('h'),
                retrieval_hint: Some(vec![0; MAX_RETRIEVAL_HINT_LEN]),
                sender_id: Some(long('s')),
            })
            .collect();

        let keys = ReliabilityKeys::for_test(1, 1..=1);
        assert!(EncryptedSdsMessage::encrypt(record, &keys).is_ok());
    }
}
