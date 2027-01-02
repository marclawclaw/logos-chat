//! What a GroupV3 member finds when it comes back after being closed for a while.

use std::ops::Range;
use std::time::Duration;

use integration_tests_core::TestHarness;
use libchat::{ConversationClass, DeliveryMsgId, DeliveryService, KvTransaction, Namespace};
use libchat::{ConversationId, ConvoStatus, Observation, PayloadOutcome};

const SARO: usize = 0;
const RAYA: usize = 1;

/// Steps virtual time past the commit finalization delay and SDS's last resend.
fn let_time_pass<const N: usize>(h: &mut TestHarness<N>) {
    for _ in 0..600 {
        h.process(Duration::from_secs(1));
    }
}

/// Hands `member` what its addresses carried, oldest first, as a store node would. `ids` picks the
/// payloads: the broadcaster's ids count up from 0.
fn replay<const N: usize>(h: &mut TestHarness<N>, member: usize, ids: Range<u64>) {
    h.tolerate_inbound_errors();
    let ids: Vec<DeliveryMsgId> = ids
        .map(|id| DeliveryMsgId::from(id.to_be_bytes().to_vec()))
        .collect();
    for address in h.client(member).delivery_addresses() {
        let ds = h.client_mut(member).ds();
        ds.fetch_messages(&address, &ids).unwrap();
    }
    h.process(Duration::ZERO);
}

fn member_count<const N: usize>(h: &mut TestHarness<N>, member: usize, convo: &str) -> usize {
    let signers = h.client(member).group_signers(convo);
    signers.map_or(0, |signers| signers.len())
}

/// Saro and Raya hear each other, so they hold the same state of `convo`.
fn saro_and_raya_hear_each_other<const N: usize>(h: &mut TestHarness<N>, convo: &str) {
    for (from, to) in [(SARO, RAYA), (RAYA, SARO)] {
        let text = format!("from {from}");
        h.client_mut(from)
            .send_content(convo, text.as_bytes())
            .unwrap();
        h.process_until(|h| h.client(to).check(convo, text.as_bytes()));
    }
}

/// Saro writes 25 messages while Raya is closed, more than one history names, and Pax reads them,
/// so Saro resends none. Nobody writes once Raya is back. The others' syncs name the last ones,
/// and each message she fetches names the ones before it. One member syncs every 30 to 45 seconds,
/// at random, so it takes a few rounds when her own sync comes first.
#[test]
fn a_member_fetches_what_it_missed_though_nobody_writes_again() {
    let mut h = TestHarness::<3>::new(|_, _| {});
    let others = [h.raya().account(), h.pax().account()];
    let convo = h.saro().create_group_convo_v3(&others, "", "").unwrap();
    h.process_until(|h| h.raya().convo_count() == 1 && h.pax().convo_count() == 1);

    h.close(RAYA);
    let texts: Vec<String> = (0..25).map(|i| format!("message {i}")).collect();
    for text in &texts {
        h.saro().send_content(&convo, text.as_bytes()).unwrap();
        h.process(Duration::from_secs(1));
    }
    let_time_pass(&mut h);
    h.restart(RAYA);

    h.process_until_within("raya reads all of them", Duration::from_mins(10), |h| {
        h.raya().received_messages().len() == texts.len()
    });
    let read: Vec<&[u8]> = h
        .raya()
        .received_messages()
        .iter()
        .map(|message| message.contents.as_slice())
        .collect();
    let sent: Vec<&[u8]> = texts.iter().map(|text| text.as_bytes()).collect();
    assert_eq!(read, sent, "once each, in the order sent");
}

/// Saro and Raya each commit an add in one epoch, and Saro closes before he hears hers. She
/// finalizes one of the two while he is away. Back long after his own commit was due, he waits to
/// hear what he missed before he finalizes, so a replay of it keeps him on her branch.
#[test]
fn a_member_back_with_a_commit_pending_does_not_fork() {
    let mut h = TestHarness::<4>::new(|_, _| {});
    let raya = [h.raya().account()];
    let convo = h.saro().create_group_convo_v3(&raya, "", "").unwrap();
    h.process_until(|h| h.raya().convo_count() == 1);

    let (pax, mira) = ([h.pax().account()], [h.mira().account()]);
    h.raya().group_add_participants(&convo, &mira).unwrap();
    h.saro().group_add_participants(&convo, &pax).unwrap();
    h.close(SARO);
    let_time_pass(&mut h);
    // Hers won, or Saro's did and she made hers again after it. Pax gets his invite from Saro.
    assert_eq!(h.mira().convo_count(), 1);
    assert!([3, 4].contains(&member_count(&mut h, RAYA, &convo)));
    h.raya().send_content(&convo, b"who is in?").unwrap();
    h.restart(SARO);

    h.process(Duration::from_secs(30));
    assert_eq!(member_count(&mut h, SARO, &convo), 2, "not final yet");
    replay(&mut h, SARO, 0..10_000);
    h.process_until_within("saro is up to date", Duration::from_secs(5), |h| {
        h.saro().check(&convo, b"who is in?")
    });
    assert_eq!(
        h.saro().group_signers(&convo).unwrap(),
        h.raya().group_signers(&convo).unwrap()
    );
    saro_and_raya_hear_each_other(&mut h, &convo);
    h.process_until_within("both are in", Duration::from_mins(10), |h| {
        h.pax().convo_count() == 1
            && member_count(h, SARO, &convo) == 4
            && member_count(h, RAYA, &convo) == 4
    });
}

/// Raya closes for an hour holding m2 back until m1 arrives. She still has it when it does.
#[test]
fn a_message_held_back_at_the_close_is_read_once_the_one_before_it_arrives() {
    let mut h = TestHarness::<2>::new(|_, _| {});
    let raya = [h.raya().account()];
    let convo = h.saro().create_group_convo_v3(&raya, "", "").unwrap();
    h.process_until(|h| h.raya().convo_count() == 1);

    h.saro().send_content(&convo, b"m1").unwrap();
    h.raya().drop_pending_payloads();
    h.saro().send_content(&convo, b"m2").unwrap();
    h.process(Duration::ZERO);
    h.close(RAYA);
    h.close(SARO);
    for _ in 0..60 {
        h.process(Duration::from_mins(1));
    }
    h.restart(RAYA);
    h.process(Duration::from_secs(5));
    assert!(h.raya().received_messages().is_empty());

    // One by one, as m2 would come again after m1.
    let mut ids = 0..1_000;
    while !h.raya().check(&convo, b"m1") {
        let id = ids.next().expect("m1 among the first payloads");
        replay(&mut h, RAYA, id..id + 1);
    }
    assert!(h.raya().check(&convo, b"m2"));
}

/// A conversation whose stored state can't be read, as after a change of its format, is listed but
/// not loaded, and the others still are.
#[test]
fn an_unreadable_conversation_does_not_take_the_others_down() {
    let mut h = TestHarness::<2>::new(|_, _| {});
    let raya = [h.raya().account()];
    let broken = h.saro().create_group_convo_v3(&raya, "", "").unwrap();
    let convo = h.saro().create_group_convo_v3(&raya, "", "").unwrap();
    h.process_until(|h| h.raya().convo_count() == 2);

    let tx = KvTransaction::begin(h.saro().store()).unwrap();
    tx.scope(Namespace::new("GroupV3"), &broken)
        .put(b"state", b"{}")
        .unwrap();
    tx.commit().unwrap();
    h.restart(SARO);

    assert_eq!(h.saro().list_all_conversations().unwrap().len(), 2);
    assert!(!h.saro().can_send(&broken));
    saro_and_raya_hear_each_other(&mut h, &convo);
}

/// What a fork leaves a member with outlives a restart: its status, and the branch it can ask.
#[test]
fn a_forked_member_still_needs_repair_after_a_restart() {
    let mut h = TestHarness::<4>::new(|_, _| {});
    let raya = [h.raya().account()];
    let convo = h.saro().create_group_convo_v3(&raya, "", "").unwrap();
    h.process_until(|h| h.raya().convo_count() == 1);

    // Saro and Raya each add Pax without hearing the other's commit, and Pax joins Saro's branch.
    let pax = [h.pax().account()];
    for i in [SARO, RAYA] {
        h.client_mut(i)
            .ds()
            .reject_publishes(|e| libchat::test_support::group_v3_wire::is_commit(&e.data));
    }
    h.tolerate_inbound_errors();
    h.saro().group_add_participants(&convo, &pax).unwrap();
    h.raya().group_add_participants(&convo, &pax).unwrap();
    for _ in 0..125 {
        h.process(Duration::from_secs(1));
    }
    for i in [SARO, RAYA] {
        h.client_mut(i).ds().accept_all_publishes();
    }
    for i in 0..3 {
        h.client_mut(i).send_content(&convo, b"hello").unwrap();
    }
    h.process(Duration::from_secs(5));
    let forked = ConvoStatus::NeedsRepair;
    assert_eq!(h.raya().convo_status(&convo).unwrap(), forked);

    h.restart(RAYA);
    h.tolerate_inbound_errors();
    assert_eq!(h.raya().convo_status(&convo).unwrap(), forked);

    assert_eq!(h.raya().group_request_readd(&convo).unwrap(), 1);
    for _ in 0..125 {
        h.process(Duration::from_secs(1));
    }
    saro_and_raya_hear_each_other(&mut h, &convo);
    let healthy = ConvoStatus::Healthy;
    assert_eq!(h.raya().convo_status(&convo).unwrap(), healthy);
}

/// Only two people under a DirectV2's name join as a direct conversation.
#[test]
fn a_direct_v2_invite_starts_a_direct_conversation() {
    let mut h = TestHarness::<3>::new(|_, _| {});
    let (raya, pax) = (h.raya().account(), h.pax().account());
    let class_heard = |h: &TestHarness<3>, convo: &str| {
        h.observed_outcomes
            .iter()
            .find_map(|observed| match observed.outcome() {
                PayloadOutcome::Inbox(inbox) if inbox.new_conversation.convo_id == convo => {
                    Some(inbox.new_conversation.class)
                }
                _ => None,
            })
    };

    let direct = h.saro().create_direct_convo_v2(raya.clone()).unwrap();
    let pair = [raya.clone()];
    let group = h.saro().create_group_convo_v3(&pair, "Us", "").unwrap();
    let trio = [raya, pax];
    let three = h.saro().create_group_convo_v3(&trio, "DM", "").unwrap();
    h.process_until(|h| h.raya().convo_count() == 3);

    assert_eq!(class_heard(&h, &direct), Some(ConversationClass::Dm));
    assert_eq!(class_heard(&h, &group), Some(ConversationClass::Group));
    assert_eq!(class_heard(&h, &three), Some(ConversationClass::Group));
}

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

/// How often Saro was told that each of `ids` was delivered.
fn times_delivered(h: &mut TestHarness<2>, ids: &[String]) -> Vec<usize> {
    let acks = h.saro().take_acks();
    let count = |id: &String| {
        let observed = h.observed_outcomes.iter().filter(|seen| {
            let PayloadOutcome::Convo(outcome) = seen.outcome() else {
                return false;
            };
            let mut observations = outcome.observations.iter();
            observations.any(|o| matches!(o, Observation::Delivered(it) if it == id))
        });
        observed.count() + acks.iter().filter(|ack| ack.message_id == *id).count()
    };
    ids.iter().map(count).collect()
}

/// Raya reads `count` messages of Saro's and dies before she confirms any. She is back after
/// `away`, and answers if `answers`. He may restart too, and still learns once that she has each.
fn what_was_read_before_a_crash_is_confirmed(
    create: Create,
    count: usize,
    away: Duration,
    answers: bool,
) {
    let mut h = TestHarness::<2>::new(|_, _| {});
    let convo = create(&mut h);
    h.process_until(|h| h.raya().convo_count() == 1);
    h.process(Duration::ZERO);

    let ids: Vec<String> = (0..count)
        .map(|i| {
            let text = format!("message {i}");
            h.saro().send_content(&convo, text.as_bytes()).unwrap()
        })
        .collect();
    h.process(Duration::ZERO);
    assert_eq!(h.raya().received_messages().len(), count);
    assert_eq!(times_delivered(&mut h, &ids), vec![0; count]);

    h.close(RAYA);
    for _ in 0..away.as_secs() {
        h.process(Duration::from_secs(1));
    }
    h.restart(SARO);
    h.restart(RAYA);
    if answers {
        h.raya().send_content(&convo, b"back").unwrap();
        h.process(Duration::ZERO);
    } else {
        for _ in 0..120 {
            h.process(Duration::from_secs(1));
        }
    }
    assert_eq!(times_delivered(&mut h, &ids), vec![1; count]);
}

const SOON: Duration = Duration::from_secs(5);
/// SDS has given up on a message by then.
const LATE: Duration = Duration::from_mins(20);

#[test]
fn what_was_read_in_a_group_before_a_crash_is_confirmed() {
    for away in [SOON, LATE] {
        what_was_read_before_a_crash_is_confirmed(group, 2, away, false);
        what_was_read_before_a_crash_is_confirmed(group, 2, away, true);
    }
}

#[test]
fn what_was_read_in_a_direct_v2_before_a_crash_is_confirmed() {
    for away in [SOON, LATE] {
        what_was_read_before_a_crash_is_confirmed(direct_v2, 2, away, false);
        what_was_read_before_a_crash_is_confirmed(direct_v2, 2, away, true);
    }
}

/// DirectV1 confirms with what a member writes only.
#[test]
fn what_was_read_in_a_direct_v1_before_a_crash_is_confirmed_by_an_answer() {
    for away in [SOON, LATE] {
        what_was_read_before_a_crash_is_confirmed(direct_v1, 2, away, true);
    }
}

/// More than one history names.
#[test]
fn a_burst_read_before_a_crash_is_confirmed() {
    for away in [SOON, LATE] {
        what_was_read_before_a_crash_is_confirmed(group, 25, away, false);
    }
}

/// Saro writes on and on, and sends again what nobody confirmed, so the chat is never quiet.
#[test]
fn what_is_read_in_a_busy_chat_is_confirmed_before_it_goes_quiet() {
    for create in [group as Create, direct_v2] {
        let mut h = TestHarness::<2>::new(|_, _| {});
        let convo = create(&mut h);
        h.process_until(|h| h.raya().convo_count() == 1);
        h.process(Duration::ZERO);
        let ids: Vec<String> = (0..50)
            .map(|i| {
                let text = format!("message {i}");
                let id = h.saro().send_content(&convo, text.as_bytes()).unwrap();
                for _ in 0..4 {
                    h.process(Duration::from_secs(1));
                }
                id
            })
            .collect();
        let told = times_delivered(&mut h, &ids);
        // SDS sends one again after a minute.
        assert_eq!(told[..30], [1; 30], "{told:?}");
    }
}
