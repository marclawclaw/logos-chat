//! What a client learns of a message it handed to the network, and sending one again under the id
//! it has: for a group, and for a direct conversation of either kind.

use std::time::Duration;

use integration_tests_core::TestHarness;
use libchat::{ChatError, ConversationId, Observation, PayloadOutcome, SendReport, SendResult};

const SARO: usize = 0;
const RAYA: usize = 1;

/// How Saro opens the conversation under test with Raya.
type Create = fn(&mut TestHarness<2>) -> ConversationId;

fn group(h: &mut TestHarness<2>) -> ConversationId {
    let raya = [h.raya().account()];
    h.saro().create_group_convo_v3(&raya, "", "").unwrap()
}

fn direct_v1(h: &mut TestHarness<2>) -> ConversationId {
    let raya = h.raya().account();
    h.saro().create_direct_convo_v1(raya).unwrap()
}

fn direct_v2(h: &mut TestHarness<2>) -> ConversationId {
    let raya = h.raya().account();
    h.saro().create_direct_convo_v2(raya).unwrap()
}

/// A conversation Raya has joined, with nothing left to report.
fn joined(create: Create) -> (TestHarness<2>, ConversationId) {
    let mut h = TestHarness::<2>::new(|_, _| {});
    let convo = create(&mut h);
    h.process_until(|h| h.raya().convo_count() == 1);
    h.process(Duration::ZERO);
    h.saro().take_send_reports();
    (h, convo)
}

fn heard(h: &mut TestHarness<2>, text: &[u8]) -> usize {
    let received = h.raya().received_messages();
    received.iter().filter(|m| m.contents == text).count()
}

fn sent(convo: &str, message_id: &str) -> SendReport {
    SendReport {
        convo_id: convo.into(),
        message_id: message_id.into(),
        result: SendResult::Sent,
    }
}

/// Raya never gets the first copy. Saro sends it again after a restart, twice, and she reads it
/// once.
fn a_lost_message_sent_again_is_read_once(create: Create) {
    let (mut h, convo) = joined(create);
    let message_id = h.saro().send_content(&convo, b"lost").unwrap();
    assert_eq!(h.saro().take_send_reports(), [sent(&convo, &message_id)]);
    h.raya().drop_pending_payloads();

    h.restart(SARO);
    for _ in 0..2 {
        h.saro().resend_content(&convo, &message_id).unwrap();
        assert_eq!(h.saro().take_send_reports(), [sent(&convo, &message_id)]);
    }
    h.process(Duration::ZERO);

    assert_eq!(heard(&mut h, b"lost"), 1);
    h.saro().send_content(&convo, b"next").unwrap();
    h.process(Duration::ZERO);
    assert_eq!(heard(&mut h, b"next"), 1);
}

#[test]
fn a_lost_group_message_sent_again_is_read_once() {
    a_lost_message_sent_again_is_read_once(group);
}

#[test]
fn a_lost_direct_message_sent_again_is_read_once() {
    a_lost_message_sent_again_is_read_once(direct_v1);
}

#[test]
fn a_lost_direct_v2_message_sent_again_is_read_once() {
    a_lost_message_sent_again_is_read_once(direct_v2);
}

/// The network refuses Saro's message, he hears so under its id, and sending it again works.
#[test]
fn a_refused_group_message_is_reported_and_can_be_sent_again() {
    let (mut h, convo) = joined(group);
    h.saro().ds().reject_publishes(|_| true);
    let message_id = h.saro().send_content(&convo, b"refused").unwrap();
    let reason = "publish rejected by the test".to_string();
    let failed = SendReport {
        result: SendResult::Failed(Some(reason)),
        ..sent(&convo, &message_id)
    };
    assert_eq!(h.saro().take_send_reports(), [failed]);

    h.saro().ds().accept_all_publishes();
    h.saro().resend_content(&convo, &message_id).unwrap();
    assert_eq!(h.saro().take_send_reports(), [sent(&convo, &message_id)]);
    h.process(Duration::ZERO);
    assert_eq!(heard(&mut h, b"refused"), 1);
}

/// What a group sends of its own accord names no message the app knows, so none of it is
/// reported.
#[test]
fn only_the_apps_own_messages_are_reported() {
    let (mut h, convo) = joined(group);
    h.saro().group_add_participants(&convo, &[]).unwrap();
    let raya = h.raya().account();
    h.saro().group_remove_participants(&convo, &[raya]).unwrap();
    for _ in 0..40 {
        h.process(Duration::from_secs(1));
    }
    assert_eq!(h.saro().take_send_reports(), []);
}

/// Nobody is there to acknowledge Saro's message for so long that SDS gives up on it. Once he sends it again
/// Raya reads it, and her answer acknowledges it.
#[test]
fn a_message_sds_gave_up_on_is_tracked_again_once_resent() {
    let (mut h, convo) = joined(group);
    h.close(RAYA);
    let message_id = h.saro().send_content(&convo, b"anyone?").unwrap();
    for _ in 0..1200 {
        h.process(Duration::from_secs(1));
    }
    h.restart(RAYA);
    h.saro().resend_content(&convo, &message_id).unwrap();
    h.process(Duration::ZERO);
    assert_eq!(heard(&mut h, b"anyone?"), 1);

    h.raya().send_content(&convo, b"here").unwrap();
    h.process(Duration::ZERO);
    let is_delivered = h.observed_outcomes.iter().any(|seen| {
        let PayloadOutcome::Convo(outcome) = seen.outcome() else {
            return false;
        };
        outcome
            .observations
            .iter()
            .any(|o| matches!(o, Observation::Delivered(id) if *id == message_id))
    });
    assert!(is_delivered, "the resent message is acknowledged");
}

/// Members can't read an earlier epoch's bytes, and an acknowledged message needs no copy.
#[test]
fn a_message_that_cannot_be_sent_again_says_so() {
    let (mut h, convo) = joined(group);
    let old = h.saro().send_content(&convo, b"old").unwrap();
    let raya = h.raya().account();
    h.saro().group_remove_participants(&convo, &[raya]).unwrap();
    for _ in 0..125 {
        h.process(Duration::from_secs(1));
    }

    for id in [old.as_str(), "unknown"] {
        let refused = h.saro().resend_content(&convo, id);
        assert!(matches!(refused, Err(ChatError::CannotResend(it)) if it == id));
    }
}
