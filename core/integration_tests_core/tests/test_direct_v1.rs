use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use chat_proto::logoschat::envelope::EnvelopeV1;
use integration_tests_core::TestHarness;
use libchat::{ChatError, PayloadOutcome};
use prost::Message;
use tracing::info;

#[test]
fn happypath_roundtrip() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();

    const S_M1: &[u8] = b"Marco";
    const R_M1: &[u8] = b"Polo";

    // Initialize TestHarness with 2 clients
    let mut harness = TestHarness::<2>::new(|_, _| {});

    //Saro Create Convo
    let particpant = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(particpant)
        .expect("saro create group");

    // Carry the invite through (commit, WelcomeReady, routing to Raya's inbox,
    // accept_welcome); settle until Raya has joined.
    harness.process_until_label("Saro Send", |h| h.raya().convo_count() == 1);

    // Saro sends a message; settle until Raya receives it.
    info!(target: "chat", "Saro -> sending: {S_M1:?}");
    harness
        .saro()
        .send_content(&convo_id, S_M1)
        .expect("saro send");

    harness.process_until(|h| h.raya().check(&convo_id, S_M1));

    // Raya replies; settle until Saro receives it.
    info!(target: "chat", "Raya -> sending:{R_M1:?}");
    harness.raya().send_content(&convo_id, R_M1).unwrap();
    harness.process_until(|h| h.saro().check(&convo_id, R_M1));

    assert!(harness.saro().check(&convo_id, R_M1));
}

#[test]
fn replayed_invite_is_ignored() {
    // Delivery can hand the same invite over twice, e.g. on a store catch-up, and the inviter
    // sends it again until it hears from us.
    const MSG: &[u8] = b"still here";

    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");

    let (invite, info) = harness.raya().ds().poll().expect("invite for raya");
    let joined = harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("raya joins");
    assert!(matches!(joined, PayloadOutcome::Inbox(_)), "{joined:?}");

    let copy = harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("the copy is ignored");
    assert!(matches!(copy, PayloadOutcome::Empty), "{copy:?}");

    harness
        .saro()
        .send_content(&convo_id, MSG)
        .expect("saro send");
    harness.process_until(|h| h.raya().check(&convo_id, MSG));
}

/// Raya restarts, and her store catch-up hands her the invite again. Her new core holds the
/// conversation it loaded from the store, and the copy is ignored without touching what she stores.
#[test]
fn an_invite_replayed_after_a_restart_is_ignored() {
    const RAYA: usize = 1;
    const MSG: &[u8] = b"before the restart";

    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");

    let (invite, info) = harness.raya().ds().poll().expect("invite for raya");
    harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("raya joins");
    harness
        .saro()
        .send_content(&convo_id, MSG)
        .expect("saro send");
    harness.process_until(|h| h.raya().check(&convo_id, MSG));
    harness.restart(RAYA);

    let stored = harness.raya().stored("GroupV1", &convo_id);
    let copy = harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("the copy is ignored");
    assert!(matches!(copy, PayloadOutcome::Empty), "{copy:?}");
    assert_eq!(harness.raya().stored("GroupV1", &convo_id), stored);
}

/// Raya restarts. Her new core lists the conversation by its record, and loads it from the
/// store to send in it.
#[test]
fn a_conversation_is_listed_and_loaded_after_a_restart() {
    const RAYA: usize = 1;
    const MSG: &[u8] = b"after the restart";

    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    let (invite, info) = harness.raya().ds().poll().expect("invite for raya");
    harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("raya joins");
    harness.restart(RAYA);

    assert_eq!(
        harness.raya().list_all_conversations().unwrap(),
        vec![convo_id.clone()]
    );
    harness
        .raya()
        .send_content(&convo_id, MSG)
        .expect("raya sends from what she stored");
    harness.process_until(|h| h.saro().check(&convo_id, MSG));
}

/// Raya restarts. Her new core loads the conversation when it opens, so she hears Saro without
/// sending first.
#[test]
fn a_restarted_member_hears_the_conversation_without_sending_first() {
    const RAYA: usize = 1;
    const MSG: &[u8] = b"after the restart";

    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    let (invite, info) = harness.raya().ds().poll().expect("invite for raya");
    harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("raya joins");
    harness.restart(RAYA);

    harness
        .saro()
        .send_content(&convo_id, MSG)
        .expect("saro send");
    harness.process_until(|h| h.raya().check(&convo_id, MSG));
}

/// Saro restarts. The conversation he created has a record, so his new core loads it.
#[test]
fn the_creator_keeps_the_conversation_across_a_restart() {
    const SARO: usize = 0;
    const FROM_RAYA: &[u8] = b"from raya";
    const FROM_SARO: &[u8] = b"from saro";

    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    let (invite, info) = harness.raya().ds().poll().expect("invite for raya");
    harness
        .raya()
        .handle_payload(&invite, Some(&info))
        .expect("raya joins");
    harness.restart(SARO);

    assert_eq!(
        harness.saro().list_all_conversations().unwrap(),
        vec![convo_id.clone()]
    );
    harness
        .raya()
        .send_content(&convo_id, FROM_RAYA)
        .expect("raya send");
    harness.process_until(|h| h.saro().check(&convo_id, FROM_RAYA));
    harness
        .saro()
        .send_content(&convo_id, FROM_SARO)
        .expect("saro sends from what he stored");
    harness.process_until(|h| h.raya().check(&convo_id, FROM_SARO));
}

#[test]
fn invite_for_another_installation_is_rejected() {
    let mut harness = TestHarness::<3>::new(|_, _| {});

    let (raya_account, pax_account) = (harness.raya().account(), harness.pax().account());
    harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo with raya");
    harness
        .saro()
        .create_direct_convo_v1(pax_account)
        .expect("saro create convo with pax");

    let (for_raya, _) = harness.raya().ds().poll().expect("invite for raya");
    let (for_pax, info) = harness.pax().ds().poll().expect("invite for pax");

    // Raya's Welcome, addressed to Pax's inbox.
    let mut forged = EnvelopeV1::decode(for_raya.as_slice()).expect("envelope");
    forged.conversation_hint = EnvelopeV1::decode(for_pax.as_slice())
        .expect("envelope")
        .conversation_hint;

    harness
        .pax()
        .handle_payload(&forged.encode_to_vec(), None)
        .expect_err("a Welcome for someone else is rejected");

    let joined = harness
        .pax()
        .handle_payload(&for_pax, Some(&info))
        .expect("pax joins");
    assert!(matches!(joined, PayloadOutcome::Inbox(_)), "{joined:?}");
}

#[test]
fn wakeup_naming_the_inbox_is_an_error() {
    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");

    // An invite's hint is its recipient's inbox id.
    let (invite, _) = harness.raya().ds().poll().expect("invite for raya");
    let inbox_id = EnvelopeV1::decode(invite.as_slice())
        .expect("envelope")
        .conversation_hint;

    let err = harness
        .raya()
        .wakeup(&inbox_id)
        .expect_err("the inbox arms no timer");
    assert!(matches!(err, ChatError::UnsupportedFunction(..)), "{err:?}");
}

#[test]
fn direct_convo_with_yourself_is_refused() {
    let mut harness = TestHarness::<1>::new(|_, _| {});

    let saro_account = harness.saro().account();
    let err = harness
        .saro()
        .create_direct_convo_v1(saro_account)
        .expect_err("no direct convo with yourself");
    assert!(matches!(err, ChatError::CannotMessageSelf), "{err:?}");
}

#[test]
fn account_listing_your_installation_does_not_seat_you_twice() {
    // An account log can endorse any key, so Raya's account may list Saro's.
    const MSG: &[u8] = b"hello";

    let mut harness = TestHarness::<2>::new(|_, _| {});

    let raya_account = harness.raya().account();
    let saro_signer = harness.saro().signer_key();
    harness.auth().endorse(raya_account.clone(), saro_signer);

    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    assert_eq!(
        harness
            .saro()
            .group_signers(&convo_id)
            .expect("members")
            .len(),
        2
    );

    harness.process_until(|h| h.raya().convo_count() == 1);
    harness
        .saro()
        .send_content(&convo_id, MSG)
        .expect("saro send");
    harness.process_until(|h| h.raya().check(&convo_id, MSG));
}

#[test]
fn members_cannot_be_added_to_a_received_direct_convo() {
    let mut harness = TestHarness::<3>::new(|_, _| {});

    let (raya_account, pax_account) = (harness.raya().account(), harness.pax().account());
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    harness.process_until(|h| h.raya().convo_count() == 1);

    let err = harness
        .raya()
        .group_add_participants(&convo_id, &[pax_account])
        .expect_err("a direct convo takes no new members");
    assert!(matches!(err, ChatError::UnsupportedFunction(..)), "{err:?}");
}

/// Saro's invitation, commit and message are all lost. Saro sends them again until Raya answers, and
/// Raya sees the message once.
#[test]
fn a_lost_message_is_sent_again_until_the_peer_answers() {
    const MSG: &[u8] = b"lost at first";
    let mut harness = TestHarness::<2>::new(|_, _| {});
    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    harness
        .saro()
        .send_content(&convo_id, MSG)
        .expect("saro send");
    harness.raya().drop_pending_payloads();

    harness.process_until(|h| h.raya().check(&convo_id, MSG));
    harness
        .raya()
        .send_content(&convo_id, b"got it")
        .expect("raya send");
    harness.process_until(|h| h.saro().check(&convo_id, b"got it"));

    // Long enough for two more copies.
    let sent = Rc::new(Cell::new(0));
    let count = sent.clone();
    harness.saro().ds().reject_publishes(move |_| {
        count.set(count.get() + 1);
        false
    });
    for _ in 0..800 {
        harness.process(Duration::from_secs(1));
    }
    assert_eq!(sent.get(), 0, "nothing is left to send again");
    let seen = harness.raya().received_messages().len();
    assert_eq!(seen, 1);
}

/// Saro restarts before the copy is due, and still sends it.
#[test]
fn a_lost_message_is_sent_again_after_a_restart() {
    const SARO: usize = 0;
    const MSG: &[u8] = b"lost at first";
    let mut harness = TestHarness::<2>::new(|_, _| {});
    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    harness.process_until(|h| h.raya().convo_count() == 1);
    harness
        .saro()
        .send_content(&convo_id, MSG)
        .expect("saro send");
    harness.raya().drop_pending_payloads();

    harness.restart(SARO);
    harness.process_until(|h| h.raya().check(&convo_id, MSG));
}

/// The first text after a restart is the same as the first one ever. It is another message, with
/// another id.
#[test]
fn the_same_text_after_a_restart_is_another_message() {
    const SARO: usize = 0;
    let mut harness = TestHarness::<2>::new(|_, _| {});
    let raya_account = harness.raya().account();
    let convo_id = harness
        .saro()
        .create_direct_convo_v1(raya_account)
        .expect("saro create convo");
    let before = harness.saro().send_content(&convo_id, b"hi").unwrap();
    harness.process_until(|h| h.raya().check(&convo_id, b"hi"));

    harness.restart(SARO);
    let after = harness.saro().send_content(&convo_id, b"hi").unwrap();
    assert_ne!(before, after);
    harness.process_until(|h| h.raya().received_messages().len() == 2);
}

/// The members of a direct conversation never change, so a revoked device could read on.
#[test]
fn a_revoked_device_is_not_written_to() {
    let mut harness = TestHarness::<2>::new(|_, _| {});
    let raya = harness.raya().account();
    let convo_id = harness.saro().create_direct_convo_v1(raya).unwrap();
    harness.process_until_label("Raya join", |h| h.raya().convo_count() == 1);

    let raya_key = harness.raya().signer_key();
    harness.auth().revoke(raya_key);
    let err = harness.saro().send_content(&convo_id, b"hi").unwrap_err();
    assert!(matches!(err, ChatError::RevokedMember(_)), "{err:?}");
}
