//! Closing a client and opening it again over the same database file: the same installation, its
//! conversations live, and what was sent meanwhile read once it is replayed from a store.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use components::EphemeralRegistry;
use crossbeam_channel::{Receiver, Sender};
use integration_tests_core::AcceptAllAuth;
use logos_account::AccountAddr;
use logos_generic_chat::{
    AddressedEnvelope, ChatClient, ChatClientBuilder, ClientError, ConversationClass, ConvoStatus,
    DbKey, DeliveryMsgId, DeliveryService, Event, GroupChange, GroupMetadata, IdentityProvider,
    InboundPayload, Installation, InvitePolicy, PendingInstallation, PublishedId,
    RegistrationService, Role, SqliteStore, StorageConfig, Transport,
};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A network whose store node keeps all it carried.
#[derive(Clone, Default, Debug)]
struct Network(Arc<Mutex<NetworkState>>);

#[derive(Default, Debug)]
struct NetworkState {
    stored: Vec<AddressedEnvelope>,
    nodes: Vec<(HashSet<String>, Sender<InboundPayload>)>,
}

/// One client's node. It hears what is published on its addresses while it runs, and never finds
/// a payload by id, so a client reads what it missed only from a replay.
#[derive(Debug)]
struct Node {
    network: Network,
    index: usize,
    inbound: Option<Receiver<InboundPayload>>,
}

impl Network {
    fn node(&self) -> Node {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = self.0.lock().unwrap();
        state.nodes.push((HashSet::new(), tx));
        Node {
            network: self.clone(),
            index: state.nodes.len() - 1,
            inbound: Some(rx),
        }
    }

    fn stored_count(&self) -> usize {
        self.0.lock().unwrap().stored.len()
    }

    /// Hands the newest node all that `addresses` carried since the store held `from` payloads.
    fn replay(&self, addresses: &[String], from: usize) {
        let state = self.0.lock().unwrap();
        let (_, newest) = state.nodes.last().expect("a node");
        for envelope in &state.stored[from..] {
            if addresses.contains(&envelope.delivery_address) {
                newest.send(payload(envelope)).expect("the node runs");
            }
        }
    }
}

fn payload(envelope: &AddressedEnvelope) -> InboundPayload {
    InboundPayload {
        data: envelope.data.clone(),
        delivery_info: None,
    }
}

impl DeliveryService for Node {
    type Error = Infallible;

    fn publish(&mut self, envelope: AddressedEnvelope) -> Result<PublishedId, Infallible> {
        let mut state = self.network.0.lock().unwrap();
        for (addresses, inbound) in &state.nodes {
            if addresses.contains(&envelope.delivery_address) {
                // A closed client's node hears nothing.
                let _ = inbound.send(payload(&envelope));
            }
        }
        state.stored.push(envelope);
        Ok(PublishedId::Unknown)
    }

    fn subscribe(&mut self, delivery_address: &str) -> Result<(), Infallible> {
        let mut state = self.network.0.lock().unwrap();
        state.nodes[self.index].0.insert(delivery_address.into());
        Ok(())
    }

    fn fetch_messages(&mut self, _: &str, _: &[DeliveryMsgId]) -> Result<(), Infallible> {
        Ok(())
    }
}

impl Transport for Node {
    fn inbound(&mut self) -> Receiver<InboundPayload> {
        self.inbound.take().expect("called once")
    }
}

/// A key package registry that can be out of reach.
#[derive(Clone, Default, Debug)]
struct Registry {
    inner: EphemeralRegistry,
    is_down: Arc<Mutex<bool>>,
}

impl RegistrationService for Registry {
    type Error = String;

    fn register(
        &mut self,
        identity: &dyn IdentityProvider,
        key_bundle: Vec<u8>,
    ) -> Result<(), String> {
        if *self.is_down.lock().unwrap() {
            return Err("registry out of reach".into());
        }
        self.inner.register(identity, key_bundle)
    }

    fn retrieve(&self, device_id: &str) -> Result<Option<Vec<u8>>, String> {
        self.inner.retrieve(device_id)
    }
}

/// What outlives the clients.
struct World {
    network: Network,
    registry: Registry,
    auth: AcceptAllAuth,
    dir: tempfile::TempDir,
}

/// An open client and its events.
struct Open {
    client: ChatClient<Node, Registry, AcceptAllAuth, SqliteStore>,
    events: Receiver<Event>,
}

impl World {
    fn new() -> Self {
        Self {
            network: Network::default(),
            registry: Registry::default(),
            auth: AcceptAllAuth::default(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn db_path(&self, name: &str) -> PathBuf {
        self.dir.path().join(format!("{name}.db"))
    }

    /// Opens `name` over its database file, as an app does at every launch.
    fn open(&self, name: &str) -> Open {
        self.try_open(name).expect("the client opens")
    }

    fn try_open(&self, name: &str) -> Result<Open, ClientError> {
        let path = self.db_path(name);
        let mut store = SqliteStore::new(StorageConfig::EncryptedWithKey {
            path: path.to_string_lossy().into_owned(),
            key: DbKey::from_encryption_key([7; 32]),
        })?;
        let installation = Installation::load_or_create(&mut store, || {
            let installation = PendingInstallation::generate().complete(an_account());
            self.auth.register(&installation);
            Ok(installation)
        })?;
        let (client, events) = ChatClientBuilder::new(installation)
            .transport(self.network.node())
            .registration(self.registry.clone())
            .auth(self.auth.clone())
            .storage(store)
            .build()?;
        Ok(Open { client, events })
    }
}

fn an_account() -> AccountAddr {
    let key = crypto::Ed25519SigningKey::generate().verifying_key();
    AccountAddr::try_from(key.as_ref()).expect("a generated key is an address")
}

impl Open {
    fn addr(&self) -> String {
        self.client.addr().to_string()
    }

    fn wait_for<T>(&self, label: &str, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let event = self
                .events
                .recv_deadline(deadline)
                .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
            if let Some(value) = pick(event) {
                return value;
            }
        }
    }

    /// The conversation someone invited this client to.
    fn wait_for_start(&self) -> (String, ConversationClass) {
        self.wait_for("ConversationStarted", |e| match e {
            Event::ConversationStarted { convo_id, class } => Some((convo_id.to_string(), class)),
            _ => None,
        })
    }

    fn wait_for_message(&self, text: &str) {
        self.wait_for(text, |e| match e {
            Event::MessageReceived { content, .. } if content == text.as_bytes() => Some(()),
            _ => None,
        })
    }

    fn wait_for_members(&self, convo: &str, count: usize) {
        let deadline = Instant::now() + TIMEOUT;
        while self.client.members(convo).unwrap().len() != count {
            assert!(Instant::now() < deadline, "no roster of {count}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn members(&self, convo: &str) -> HashSet<String> {
        let members = self.client.participants(convo).unwrap();
        members.iter().map(AccountAddr::to_string).collect()
    }
}

/// Each writes to the other.
fn both_directions_work(convo: &str, saro: &mut Open, raya: &mut Open) {
    saro.client.send_message(convo, b"ping from saro").unwrap();
    raya.wait_for_message("ping from saro");
    raya.client.send_message(convo, b"ping from raya").unwrap();
    saro.wait_for_message("ping from raya");
}

/// How Saro opens the conversation under test with the account given.
type Create = fn(&mut Open, &str) -> String;

/// Saro opens a conversation with Raya and they talk. Raya closes, Saro writes to her, and she
/// opens again over her database: she reads his message once it is replayed, the roster is as it
/// was, and both directions work. So they do after Saro, the creator, restarts too.
fn survives_a_restart_of_either_side(create: Create) {
    let world = World::new();
    let mut saro = world.open("saro");
    let mut raya = world.open("raya");
    let addr = raya.addr();
    let convo = create(&mut saro, &addr);
    raya.wait_for_start();
    both_directions_work(&convo, &mut saro, &mut raya);
    let roster = raya.members(&convo);
    assert_eq!(roster, HashSet::from([saro.addr(), raya.addr()]));

    drop(raya);
    let closed_at = world.network.stored_count();
    for text in ["while you were away", "and another"] {
        saro.client.send_message(&convo, text.as_bytes()).unwrap();
    }
    let mut raya = world.open("raya");
    assert_eq!(raya.addr(), addr);
    assert_eq!(raya.client.list_all_conversations().unwrap(), [&*convo]);
    assert!(raya.client.can_send(&convo));
    assert_eq!(raya.members(&convo), roster);

    let addresses = raya.client.delivery_addresses();
    world.network.replay(&addresses, closed_at);
    raya.wait_for_message("while you were away");
    raya.wait_for_message("and another");
    both_directions_work(&convo, &mut saro, &mut raya);

    drop(saro);
    let mut saro = world.open("saro");
    assert_eq!(saro.members(&convo), roster);
    both_directions_work(&convo, &mut saro, &mut raya);
}

#[test]
fn a_group_survives_a_restart() {
    survives_a_restart_of_either_side(|saro, raya| {
        let metadata = GroupMetadata::new("climbing", "");
        let convo = saro
            .client
            .create_group_conversation(&[raya], metadata)
            .unwrap();
        assert_eq!(saro.client.convo_type(&convo).unwrap(), "GroupV3");
        convo
    });
}

#[test]
fn a_direct_conversation_survives_a_restart() {
    survives_a_restart_of_either_side(|saro, raya| {
        let convo = saro.client.create_direct_conversation(raya).unwrap();
        assert_eq!(saro.client.convo_type(&convo).unwrap(), "DirectV1");
        convo
    });
}

#[test]
fn a_direct_v2_conversation_survives_a_restart() {
    survives_a_restart_of_either_side(|saro, raya| {
        let convo = saro.client.create_direct_conversation_v2(raya).unwrap();
        assert_eq!(saro.client.convo_type(&convo).unwrap(), "DirectV2");
        convo
    });
}

/// A direct conversation made as a DirectV2 starts as one for the peer too, and reports what the
/// peer holds, also for a message sent before the sender restarted.
#[test]
fn a_direct_v2_conversation_reports_delivery_across_a_restart() {
    let world = World::new();
    let mut saro = world.open("saro");
    let mut raya = world.open("raya");
    let addr = raya.addr();
    let convo = saro.client.create_direct_conversation_v2(&addr).unwrap();
    assert_eq!(
        raya.wait_for_start(),
        (convo.clone(), ConversationClass::Dm)
    );

    let sent = saro.client.send_message(&convo, b"hello").unwrap();
    raya.wait_for_message("hello");
    drop(saro);
    let saro = world.open("saro");
    raya.client.send_message(&convo, b"hi").unwrap();

    let delivered = saro.wait_for("MessageDelivered", |e| match e {
        Event::MessageDelivered { message_id, .. } => Some(message_id),
        _ => None,
    });
    assert_eq!(delivered, sent);
}

/// Saro takes Raya's key package from the registry while she is closed, and invites her with it.
/// She registers a new one on opening, and still reads the invite the old one answers, then what
/// was written in the conversation it starts.
#[test]
fn an_invite_sent_while_closed_is_read_after_the_restart() {
    let world = World::new();
    let mut saro = world.open("saro");
    let raya = world.open("raya");
    let addr = raya.addr();
    drop(raya);

    let closed_at = world.network.stored_count();
    let metadata = GroupMetadata::new("climbing", "");
    let convo = saro
        .client
        .create_group_conversation(&[&addr], metadata)
        .unwrap();
    saro.client.send_message(&convo, b"saturday?").unwrap();

    let mut raya = world.open("raya");
    let inbox = raya.client.delivery_addresses();
    assert_eq!(inbox.len(), 1, "only the inbox before any conversation");
    world.network.replay(&inbox, closed_at);
    assert_eq!(raya.wait_for_start().0, convo);

    let addresses = raya.client.delivery_addresses();
    assert_eq!(addresses.len(), 2);
    world.network.replay(&addresses, closed_at);
    raya.wait_for_message("saturday?");
    both_directions_work(&convo, &mut saro, &mut raya);
}

/// Saro adds Pax and closes before the add is final. Opened again he finalizes it and sends Pax
/// the invite he kept, and the three agree on the roster and hear each other.
#[test]
fn an_add_not_final_at_the_close_lands_after_the_restart() {
    let world = World::new();
    let mut saro = world.open("saro");
    let mut raya = world.open("raya");
    let mut pax = world.open("pax");
    let metadata = GroupMetadata::new("climbing", "");
    let convo = saro
        .client
        .create_group_conversation(&[&raya.addr()], metadata)
        .unwrap();
    raya.wait_for_start();

    let pax_addr = pax.addr();
    saro.client
        .add_group_participants(&convo, &[&pax_addr])
        .unwrap();
    drop(saro);
    let mut saro = world.open("saro");

    assert_eq!(pax.wait_for_start().0, convo);
    for member in [&saro, &raya, &pax] {
        member.wait_for_members(&convo, 3);
    }
    both_directions_work(&convo, &mut saro, &mut raya);
    both_directions_work(&convo, &mut saro, &mut pax);
}

/// A client that registered a key package before opens with its registry out of reach; a new one
/// does not, as nobody could invite it.
#[test]
fn only_a_client_opened_before_opens_without_its_registry() {
    let world = World::new();
    let mut saro = world.open("saro");
    let mut raya = world.open("raya");
    let convo = saro
        .client
        .create_direct_conversation(&raya.addr())
        .unwrap();
    raya.wait_for_start();
    drop(saro);

    *world.registry.is_down.lock().unwrap() = true;
    let mut saro = world.open("saro");
    both_directions_work(&convo, &mut saro, &mut raya);
    assert!(world.try_open("pax").is_err());
}

/// Saro renames the group and makes Raya an admin, and each hears of it. Both restart, and Raya
/// uses her role.
#[test]
fn a_groups_name_and_roles_survive_a_restart() {
    let world = World::new();
    let mut saro = world.open("saro");
    let raya = world.open("raya");
    let (saro_addr, raya_addr) = (saro.addr(), raya.addr());
    let convo = saro
        .client
        .create_group_conversation(&[&raya_addr], GroupMetadata::new("weekend", ""))
        .unwrap();
    raya.wait_for_start();
    let roles = raya.client.group_roles(&convo).unwrap();
    assert_eq!(roles.admins, [saro_addr.parse().unwrap()]);

    let sailing = GroupMetadata::new("sailing", "trip");
    saro.client
        .set_group_metadata(&convo, sailing.clone())
        .unwrap();
    saro.client
        .set_member_role(&convo, &raya_addr, Role::Admin)
        .unwrap();
    let expected = [
        GroupChange::Metadata(sailing),
        GroupChange::Role {
            account: raya_addr.parse().unwrap(),
            role: Role::Admin,
        },
    ];
    for change in expected {
        saro.wait_for("GroupChangeMade", |e| match e {
            Event::GroupChangeMade { change: made, .. } if made == change => Some(()),
            _ => None,
        });
    }
    for _ in 0..2 {
        raya.wait_for("ConversationDetailsChanged", |e| {
            matches!(e, Event::ConversationDetailsChanged { .. }).then_some(())
        });
    }

    drop((saro, raya));
    let saro = world.open("saro");
    let mut raya = world.open("raya");
    for open in [&saro, &raya] {
        assert_eq!(open.client.group_metadata(&convo).unwrap().name, "sailing");
        assert_eq!(open.client.group_roles(&convo).unwrap().admins.len(), 2);
    }
    raya.client
        .set_invite_policy(&convo, InvitePolicy::Admins)
        .unwrap();
    saro.wait_for("ConversationDetailsChanged", |e| {
        matches!(e, Event::ConversationDetailsChanged { .. }).then_some(())
    });
    let roles = saro.client.group_roles(&convo).unwrap();
    assert_eq!(roles.invite_policy, InvitePolicy::Admins);
}

/// Raya leaves. Both hear of it, she hears it again after a restart, and an invite brings her back.
#[test]
fn a_member_leaves_restarts_and_is_invited_again() {
    let world = World::new();
    let mut saro = world.open("saro");
    let mut raya = world.open("raya");
    let raya_addr = raya.addr();
    let convo = saro
        .client
        .create_group_conversation(&[&raya_addr], GroupMetadata::new("weekend", ""))
        .unwrap();
    raya.wait_for_start();
    let subscribed = raya.client.delivery_addresses().len();
    assert!(saro.client.leave_group(&convo).is_err(), "the last admin");

    raya.client.leave_group(&convo).unwrap();
    assert!(raya.client.send_message(&convo, b"one more").is_err());
    let is_closed = |e| match e {
        Event::ConversationStatusChanged {
            status: ConvoStatus::Closed,
            ..
        } => Some(()),
        _ => None,
    };
    raya.wait_for("the end", is_closed);
    saro.wait_for_members(&convo, 1);
    let deadline = Instant::now() + TIMEOUT;
    while raya.client.delivery_addresses().len() == subscribed {
        assert!(Instant::now() < deadline, "still subscribed");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(raya);
    let mut raya = world.open("raya");
    assert!(raya.client.has_left(&convo).unwrap());
    assert_eq!(
        raya.client.conversation_status(&convo).unwrap(),
        ConvoStatus::Closed
    );
    raya.wait_for("the end again", is_closed);

    saro.client
        .add_group_participants(&convo, &[&raya_addr])
        .unwrap();
    raya.wait_for("ConversationRejoined", |e| {
        matches!(e, Event::ConversationRejoined { .. }).then_some(())
    });
    assert!(!raya.client.has_left(&convo).unwrap());
    saro.wait_for_members(&convo, 2);
    both_directions_work(&convo, &mut saro, &mut raya);
}
