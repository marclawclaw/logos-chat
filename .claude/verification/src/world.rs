//! Real chat clients (`libchat::Core`), with the network and each member's clock in our hands.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::{self, Debug};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use components::EphemeralRegistry;
use crypto::{Ed25519Signature, Ed25519SigningKey};
use libchat::test_support::MemStore;
use libchat::{
    AddressedEnvelope, AuthResult, AuthService, Clock, ConversationId, ConvoStatus, Core,
    DeliveryInfo, DeliveryMsgId, DeliveryService, IdentityProvider, MockClock, Observation,
    ParticipantId, PayloadOutcome, PublishedId, SignerKey, SignerRef, WakeupService,
};

use crate::Scenario;

pub type Who = usize;
pub const NAMES: [&str; 4] = ["Saro", "Raya", "Pax", "Mira"];
/// The group's name, which the network must not see.
pub const GROUP_NAME: &str = "surprise party";

struct Ident {
    who: Who,
    account: Who,
    signer: SignerKey,
    key: Ed25519SigningKey,
}

impl IdentityProvider for Ident {
    fn signer_key(&self) -> SignerRef<'_> {
        &self.signer
    }
    fn participant_id(&self) -> ParticipantId {
        participant(self.account)
    }
    fn display_name(&self) -> String {
        NAMES[self.who].into()
    }
    fn sign(&self, payload: &[u8]) -> Ed25519Signature {
        self.key.sign(payload)
    }
}

fn participant(account: Who) -> ParticipantId {
    NAMES[account].as_bytes().into()
}

/// The accounts: who each signer acts for, and which signers were revoked.
#[derive(Clone, Debug, Default)]
struct Accounts(Arc<Mutex<Vec<(ParticipantId, SignerKey, bool)>>>);

impl Accounts {
    fn endorse(&self, account: Who, signer: &SignerKey) {
        let mut accounts = self.0.lock().unwrap();
        accounts.push((participant(account), signer.clone(), false));
    }
}

impl AuthService for Accounts {
    type Error = String;

    fn validate_signer(&self, signer: SignerKey, of: ParticipantId) -> Result<AuthResult, String> {
        let accounts = self.0.lock().unwrap();
        Ok(
            match accounts.iter().find(|(p, s, _)| *p == of && *s == signer) {
                Some((_, _, false)) => AuthResult::Valid,
                Some((_, _, true)) => AuthResult::Revoked,
                None => AuthResult::Invalid,
            },
        )
    }

    fn signers_for_participant(&self, of: &ParticipantId) -> Result<Vec<SignerKey>, String> {
        let accounts = self.0.lock().unwrap();
        let of = accounts
            .iter()
            .filter(|(p, _, revoked)| p == of && !revoked);
        Ok(of.map(|(_, s, _)| s.clone()).collect())
    }

    /// The keys one after the other. Nobody here forges one.
    fn endorsement(&self, of: &ParticipantId) -> Option<Vec<u8>> {
        let signers = self.signers_for_participant(of).ok()?;
        Some(signers.iter().flat_map(|s| s.as_bytes().to_vec()).collect())
    }

    fn is_endorsed_in(&self, shown: &[u8], _: &ParticipantId, signer: SignerRef) -> bool {
        shown.chunks(32).any(|key| key == signer.as_bytes())
    }
}

/// Everything anyone published, in order. It is also the store that members fetch from.
type Wire = Rc<RefCell<Vec<AddressedEnvelope>>>;

/// One member's end of the network.
struct Net {
    wire: Wire,
    /// Up to where this member has received.
    at: usize,
    own: HashSet<usize>,
    listens: HashSet<String>,
    fetched: VecDeque<usize>,
    /// Whether members can fetch what they missed.
    store: bool,
}

impl Debug for Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Net")
    }
}

impl Net {
    fn next(&mut self) -> Option<(Vec<u8>, DeliveryInfo)> {
        let wire = self.wire.borrow();
        let info = |i: usize| DeliveryInfo {
            delivery_msg_id: DeliveryMsgId::from((i as u64).to_be_bytes().to_vec()),
        };
        if let Some(i) = self.fetched.pop_front() {
            return Some((wire[i].data.clone(), info(i)));
        }
        while self.at < wire.len() {
            let i = self.at;
            self.at += 1;
            if !self.own.contains(&i) && self.listens.contains(&wire[i].delivery_address) {
                return Some((wire[i].data.clone(), info(i)));
            }
        }
        None
    }
}

impl DeliveryService for Net {
    type Error = String;

    fn publish(&mut self, envelope: AddressedEnvelope) -> Result<PublishedId, String> {
        let mut wire = self.wire.borrow_mut();
        let i = wire.len();
        self.own.insert(i);
        wire.push(envelope);
        Ok(PublishedId::Known(DeliveryMsgId::from(
            (i as u64).to_be_bytes().to_vec(),
        )))
    }

    fn subscribe(&mut self, address: &str) -> Result<(), String> {
        self.listens.insert(address.into());
        Ok(())
    }

    fn fetch_messages(&mut self, address: &str, ids: &[DeliveryMsgId]) -> Result<(), String> {
        if !self.store {
            return Err("no store answers".into());
        }
        let wire = self.wire.borrow();
        for id in ids {
            let i = <[u8; 8]>::try_from(id.as_bytes()).map(u64::from_be_bytes);
            if let Ok(i) = i
                && wire
                    .get(i as usize)
                    .is_some_and(|e| e.delivery_address == address)
            {
                self.fetched.push_back(i as usize);
            }
        }
        Ok(())
    }
}

/// Wakeups come from `World::wait`, not from a timer.
#[derive(Debug)]
struct NoTimer;

impl WakeupService for NoTimer {
    fn wakeup_in(&mut self, _: Duration, _: ConversationId) {}
}

type Client = Core<(Ident, Accounts, Net, EphemeralRegistry, NoTimer, MemStore)>;

struct Member {
    core: Client,
    clock: MockClock,
    signer: SignerKey,
    account: Who,
}

/// A message on a member's screen.
#[derive(Clone, Debug)]
pub struct Shown {
    pub text: String,
    pub author: Option<Who>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When {
    /// A step of the scenario.
    Scenario,
    /// Afterwards, so that members notice a split: they compare notes only in messages.
    ToNotice,
    /// At the very end, when everything has been repaired that can be.
    Last,
}

/// A message that a member's app accepted for sending.
#[derive(Clone, Debug)]
pub struct Sent {
    pub by: Who,
    pub text: String,
    id: String,
    /// The member list on the author's screen at that moment, the author included.
    pub listed: BTreeSet<Who>,
    pub when: When,
    /// The author's epoch. It grows by one with each change of members. 0 in a direct chat.
    epoch: u64,
    /// Its place on the wire.
    place: usize,
}

pub struct World {
    members: Vec<Member>,
    accounts: Accounts,
    wire: Wire,
    pub convo: String,
    /// What each member's screen shows, in order.
    pub shown: Vec<Vec<Shown>>,
    pub sent: Vec<Sent>,
    /// Ids that the app reported as "Delivered", by member.
    delivered: Vec<HashSet<String>>,
    /// Each member's epoch when they first received what is at this place on the wire.
    received: HashMap<(Who, usize), u64>,
    /// The network hands each member every payload garbled, then as it was, then again.
    pub meddling: bool,
    /// A chat between two, whose members never change.
    pub direct: bool,
}

impl World {
    /// The first member starts a chat with the next ones, and all have joined.
    pub fn new(scenario: &Scenario) -> Self {
        let members = scenario.members;
        let wire = Wire::default();
        let accounts = Accounts::default();
        let registry = EphemeralRegistry::new();
        let clients = (0..NAMES.len()).map(|who| {
            let key = Ed25519SigningKey::generate();
            let signer = SignerKey::from(key.verifying_key());
            let new_device = scenario.new_device.filter(|(device, _)| *device == who);
            let account = new_device.map_or(who, |(_, of)| of);
            let ident = Ident {
                who,
                account,
                signer: signer.clone(),
                key,
            };
            if new_device.is_none() {
                accounts.endorse(account, &signer);
            }
            let net = Net {
                wire: wire.clone(),
                at: 0,
                own: HashSet::new(),
                listens: HashSet::new(),
                fetched: VecDeque::new(),
                store: scenario.store,
            };
            let store = MemStore::new();
            let mut core = Client::new_with_name(
                ident,
                accounts.clone(),
                net,
                registry.clone(),
                NoTimer,
                store,
            )
            .expect("a client");
            let clock = MockClock::new();
            core.set_clock(Clock::Mock(clock.clone()));
            Member {
                core,
                clock,
                signer,
                account,
            }
        });
        let clients = clients.collect();
        let mut world = World {
            members: clients,
            accounts,
            wire,
            convo: String::new(),
            shown: vec![vec![]; NAMES.len()],
            sent: vec![],
            delivered: vec![HashSet::new(); NAMES.len()],
            received: HashMap::new(),
            meddling: scenario.meddling,
            direct: scenario.direct,
        };
        let others: Vec<ParticipantId> = (1..members).map(|w| NAMES[w].as_bytes().into()).collect();
        let saro = &mut world.members[0].core;
        world.convo = if scenario.direct {
            saro.create_direct_convo(others[0].clone())
        } else {
            saro.create_group_convo_v3(&others, GROUP_NAME, "")
        }
        .expect("a chat");
        for _ in 0..2 {
            (0..members).for_each(|who| world.hear(who));
        }
        for who in 0..members {
            assert_eq!(
                world.listed(who).len(),
                members,
                "{} did not join",
                NAMES[who]
            );
        }
        world
    }

    fn name(&self, signer: &SignerKey) -> Option<Who> {
        self.members.iter().position(|m| m.signer == *signer)
    }

    /// The member list on this member's screen. Empty without the chat.
    pub fn listed(&self, who: Who) -> BTreeSet<Who> {
        let signers = self.members[who].core.group_signers(&self.convo);
        signers
            .unwrap_or_default()
            .iter()
            .filter_map(|s| self.name(s.signer()))
            .collect()
    }

    /// This member has the chat and can write in it.
    pub fn in_chat(&self, who: Who) -> bool {
        self.members[who].core.can_send(&self.convo)
    }

    fn epoch(&self, who: Who) -> u64 {
        let data = self.members[who].core.debug_data(&self.convo);
        data.ok()
            .and_then(|d| d.get("epoch")?.as_u64())
            .unwrap_or(0)
    }

    /// This member was already past the epoch that the message was written in when they received it.
    pub fn was_ahead_of(&self, who: Who, sent: &Sent) -> bool {
        let received = self.received.get(&(who, sent.place));
        received.is_some_and(|epoch| *epoch > sent.epoch)
    }

    fn take(&mut self, who: Who, outcome: PayloadOutcome) {
        let PayloadOutcome::Convo(outcome) = outcome else {
            return;
        };
        for observation in outcome.observations {
            match observation {
                Observation::Content(c) => {
                    let text = String::from_utf8_lossy(&c.bytes).into_owned();
                    let author = self.name(c.sender.signer());
                    self.shown[who].push(Shown { text, author });
                }
                Observation::Delivered(id) => drop(self.delivered[who].insert(id)),
                _ => {}
            }
        }
    }

    /// This member receives everything that waits for them.
    pub fn hear(&mut self, who: Who) {
        while let Some((data, info)) = self.members[who].core.ds().next() {
            let place = <[u8; 8]>::try_from(info.delivery_msg_id.as_bytes()).expect("ours");
            let place = u64::from_be_bytes(place) as usize;
            let epoch = self.epoch(who);
            self.received.entry((who, place)).or_insert(epoch);
            let mut copies = vec![data.clone()];
            if self.meddling {
                let mut garbled = data.clone();
                let middle = garbled.len() / 2;
                garbled[middle] ^= 1;
                copies = vec![garbled, data.clone(), data];
            }
            for data in copies {
                // An app logs a refused payload and goes on, as `worker_loop` does.
                if let Ok(outcome) = self.members[who].core.handle_payload(&data, Some(&info)) {
                    self.take(who, outcome);
                }
            }
        }
    }

    /// What waits for this member never arrives. The store still has it.
    pub fn lose(&mut self, who: Who) {
        while self.members[who].core.ds().next().is_some() {}
    }

    /// Time passes for this member, and their app's timer fires.
    pub fn wait(&mut self, who: Who, time: Duration) {
        self.members[who].clock.advance(time);
        let convo = self.convo.clone();
        if let Ok(outcome) = self.members[who].core.wakeup(&convo) {
            self.take(who, outcome);
        }
    }

    /// Whether the app took the message.
    pub fn write(&mut self, by: Who, when: When) -> bool {
        let n = self.sent.iter().filter(|s| s.by == by).count() + 1;
        let text = format!("{}'s message {n}", NAMES[by]);
        let listed = self.listed(by);
        let epoch = self.epoch(by);
        let place = self.wire.borrow().len();
        let sent = self.members[by]
            .core
            .send_content(&self.convo, text.as_bytes());
        let Ok(id) = sent else { return false };
        self.sent.push(Sent {
            by,
            text,
            id,
            listed,
            when,
            epoch,
            place,
        });
        true
    }

    /// Whether the app took the change.
    pub fn add(&mut self, by: Who, whom: Who) -> bool {
        let whom = [NAMES[whom].as_bytes().into()];
        let core = &mut self.members[by].core;
        core.group_add_participants(&self.convo, &whom).is_ok()
    }

    /// Whether the app took the change.
    pub fn remove(&mut self, by: Who, whom: Who) -> bool {
        let whom = [NAMES[whom].as_bytes().into()];
        let core = &mut self.members[by].core;
        core.group_remove_participants(&self.convo, &whom).is_ok()
    }

    /// Whether the app took it.
    pub fn leave(&mut self, who: Who) -> bool {
        self.members[who].core.group_leave(&self.convo).is_ok()
    }

    /// Whose account this is a device of.
    pub fn account(&self, who: Who) -> Who {
        self.members[who].account
    }

    /// The account owner starts to use this device.
    pub fn endorse(&mut self, who: Who) {
        let Member {
            signer, account, ..
        } = &self.members[who];
        self.accounts.endorse(*account, signer);
    }

    /// The account owner withdraws this device, as for a stolen one.
    pub fn revoke(&mut self, who: Who) {
        self.accounts.0.lock().unwrap()[who].2 = true;
    }

    /// This member's app asks the group to take them back in.
    pub fn repair(&mut self, who: Who) -> bool {
        self.members[who].core.group_repair(&self.convo).is_ok()
    }

    /// The app says that this member's side of the chat needs repair.
    pub fn needs_repair(&self, who: Who) -> bool {
        let status = self.members[who].core.convo_status(&self.convo);
        matches!(status, Ok(ConvoStatus::NeedsRepair))
    }

    /// Everybody is online and time passes, longer than all retries of the code take.
    pub fn calm_down(&mut self) {
        for _ in 0..32 {
            (0..NAMES.len()).for_each(|who| self.hear(who));
            (0..NAMES.len()).for_each(|who| self.wait(who, Duration::from_secs(61)));
        }
        for _ in 0..2 {
            (0..NAMES.len()).for_each(|who| self.hear(who));
            (0..NAMES.len()).for_each(|who| self.wait(who, Duration::from_secs(1)));
        }
    }

    pub fn said_delivered(&self, sent: &Sent) -> bool {
        self.delivered[sent.by].contains(&sent.id)
    }

    /// Whether `text` went over the network as it is.
    pub fn on_the_wire(&self, text: &str) -> bool {
        let has = |data: &[u8]| data.windows(text.len()).any(|w| w == text.as_bytes());
        self.wire.borrow().iter().any(|e| has(&e.data))
    }
}
