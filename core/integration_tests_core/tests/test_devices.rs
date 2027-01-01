//! One account on several computers: a laptop, and a desktop that comes later.

use std::time::Duration;

use integration_tests_core::{TestClient, TestHarness};
use libchat::{ChatError, GroupChange, InvitePolicy, Observation, ParticipantId, SignerKey};

/// Saro's laptop, Raya, Pax, and Saro's desktop.
const LAPTOP: usize = 0;
const RAYA: usize = 1;
const PAX: usize = 2;
const DESKTOP: usize = 3;

fn pass<const N: usize>(h: &mut TestHarness<N>, seconds: u64) {
    for _ in 0..seconds {
        h.process(Duration::from_secs(1));
    }
}

/// Long enough for the members to notice an installation, take turns, and finalize.
fn settle(h: &mut TestHarness<4>) {
    pass(h, 10 * 60);
}

/// The desktop's account does not name it yet.
fn harness() -> TestHarness<4> {
    let names = ["saro", "raya", "pax", "saro"].map(String::from);
    let mut h = TestHarness::with_names(names, |_, _| {});
    let desktop = h.client(DESKTOP).signer_key();
    h.auth().forget(&desktop);
    h
}

/// Saro starts to use the desktop.
fn endorse_desktop(h: &mut TestHarness<4>) {
    let desktop = h.client(DESKTOP);
    let (account, signer) = (desktop.account(), desktop.signer_key());
    h.auth().endorse(account, signer);
}

/// Saro makes a group with Raya and Pax on the laptop, and is its one admin.
fn group(h: &mut TestHarness<4>) -> String {
    let members = [h.client(RAYA).account(), h.client(PAX).account()];
    let convo = h
        .client_mut(LAPTOP)
        .create_group_convo_v3(&members, "weekend", "")
        .unwrap();
    h.process_until(|h| h.client(RAYA).convo_count() == 1 && h.client(PAX).convo_count() == 1);
    convo
}

fn seats(client: &TestClient, convo: &str) -> Vec<SignerKey> {
    let mut signers: Vec<_> = client
        .group_signers(convo)
        .unwrap()
        .iter()
        .map(|s| s.signer().clone())
        .collect();
    signers.sort_unstable_by_key(|s| s.to_string());
    signers
}

fn is_seated(h: &mut TestHarness<4>, who: usize, by: usize, convo: &str) -> bool {
    let signer = h.client(who).signer_key();
    seats(h.client(by), convo).contains(&signer)
}

fn hear_each_other(h: &mut TestHarness<4>, convo: &str, who: &[usize]) {
    for &from in who {
        let text = format!("from {from} {}", h.client(from).received_messages().len());
        h.client_mut(from)
            .send_content(convo, text.as_bytes())
            .unwrap();
        h.process_until(|h| {
            who.iter()
                .all(|&to| to == from || h.client(to).check(convo, text.as_bytes()))
        });
    }
}

fn is_delivered(client: &TestClient, convo: &str, id: &str) -> bool {
    client
        .observations(convo)
        .any(|o| matches!(o, Observation::Delivered(delivered) if delivered == id))
}

#[test]
fn a_new_conversation_has_both_computers_of_both_sides() {
    let names = ["saro", "raya", "raya", "saro"].map(String::from);
    let mut h = TestHarness::<4>::with_names(names, |_, _| {});
    let raya = h.client(RAYA).account();
    let saro = h.client_mut(LAPTOP);
    let convos = [
        saro.create_direct_convo_v1(raya.clone()).unwrap(),
        saro.create_direct_convo_v2(raya.clone()).unwrap(),
        saro.create_group_convo_v3(&[raya], "us", "").unwrap(),
    ];
    h.process_until(|h| (0..4).all(|i| h.client(i).convo_count() == 3));
    for convo in &convos {
        hear_each_other(&mut h, convo, &[0, 1, 2, 3]);
    }
}

#[test]
fn a_new_computer_joins_the_chats_its_account_is_in() {
    let mut h = harness();
    let convo = group(&mut h);
    let raya = h.client(RAYA).account();
    let direct = h.client_mut(LAPTOP).create_direct_convo_v2(raya).unwrap();
    h.process_until(|h| h.client(RAYA).convo_count() == 2);

    endorse_desktop(&mut h);
    h.process_until(|h| h.client(DESKTOP).convo_count() == 2);
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[LAPTOP, RAYA, PAX, DESKTOP]);
    hear_each_other(&mut h, &direct, &[LAPTOP, RAYA, DESKTOP]);
    // Each computer of an admin's is one.
    let rename = GroupChange::Metadata {
        name: "sailing".into(),
        desc: String::new(),
    };
    h.client_mut(DESKTOP).group_change(&convo, rename).unwrap();
    settle(&mut h);
    assert_eq!(
        h.client(PAX).convo_metadata(&convo).unwrap().name,
        "sailing"
    );
}

/// The laptop is lost, and it was the only computer of the group's only admin.
#[test]
fn the_others_take_an_admin_back_in_who_lost_their_only_computer() {
    let mut h = harness();
    let convo = group(&mut h);
    h.close(LAPTOP);
    endorse_desktop(&mut h);
    settle(&mut h);

    hear_each_other(&mut h, &convo, &[RAYA, PAX, DESKTOP]);
    let saro = h.client(DESKTOP).account();
    let roles = h.client(PAX).group_roles(&convo).unwrap();
    assert_eq!(roles.admins, [saro]);
    assert!(roles.is_enforced);
}

/// The same, and Saro also takes the lost laptop off the account at once. It must not go before the
/// desktop is in, or the account would have to be invited again.
#[test]
fn a_replaced_computer_goes_once_the_new_one_is_in() {
    let mut h = harness();
    let convo = group(&mut h);
    h.close(LAPTOP);
    let laptop = h.client(LAPTOP).signer_key();
    endorse_desktop(&mut h);
    h.auth().revoke(laptop);
    settle(&mut h);

    hear_each_other(&mut h, &convo, &[RAYA, PAX, DESKTOP]);
    assert_eq!(seats(h.client(RAYA), &convo).len(), 3);
}

/// The computer that replaces a revoked one can't be invited. The revoked one goes all the same.
#[test]
fn a_revoked_computer_does_not_wait_for_ever() {
    let names = ["raya", "saro", "pax", "saro"].map(String::from);
    let mut h = TestHarness::with_names(names, |_, _| {});
    let (laptop, desktop) = (h.client(1).signer_key(), h.client(DESKTOP).signer_key());
    h.auth().forget(&desktop);
    let convo = group(&mut h);
    h.close(1);
    endorse_desktop(&mut h);
    h.registry().unregister(&desktop.to_string());
    h.auth().revoke(laptop);
    pass(&mut h, 20 * 60);

    hear_each_other(&mut h, &convo, &[0, PAX]);
    assert_eq!(seats(h.client(0), &convo).len(), 2);
}

#[test]
fn a_group_where_only_admins_invite_lets_a_members_new_computer_in() {
    let names = ["raya", "saro", "pax", "saro"].map(String::from);
    let mut h = TestHarness::with_names(names, |_, _| {});
    let desktop = h.client(DESKTOP).signer_key();
    h.auth().forget(&desktop);
    let convo = group(&mut h);
    let policy = GroupChange::InvitePolicy(InvitePolicy::Admins);
    h.client_mut(0).group_change(&convo, policy).unwrap();
    settle(&mut h);

    // The admin is away.
    h.close(0);
    endorse_desktop(&mut h);
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[1, 2, DESKTOP]);
}

/// Pax runs a version that refuses what Raya would do. She has to leave it to an admin, or the
/// group splits.
#[test]
fn with_an_older_version_in_the_group_only_an_admin_adds_an_admins_computer() {
    let mut h = harness();
    h.client_mut(PAX)
        .register_keypackage_without_devices()
        .unwrap();
    let convo = group(&mut h);
    endorse_desktop(&mut h);
    h.close(LAPTOP);
    settle(&mut h);
    assert!(!is_seated(&mut h, DESKTOP, RAYA, &convo));
    let saro = [h.client(DESKTOP).account()];
    let refused = h.client_mut(RAYA).group_add_participants(&convo, &saro);
    assert!(matches!(refused, Err(ChatError::NotAnAdmin)), "{refused:?}");
    hear_each_other(&mut h, &convo, &[RAYA, PAX]);

    h.restart(LAPTOP);
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[LAPTOP, RAYA, PAX, DESKTOP]);
}

/// Saro removes Pax just as a new computer of Pax's comes in. Whichever happens first, Pax is out.
#[test]
fn somebody_removed_does_not_come_back_with_another_computer() {
    for head_start in [30, 61, 119, 180] {
        let names = ["saro", "raya", "pax", "pax"].map(String::from);
        let mut h = TestHarness::with_names(names, |_, _| {});
        let second = h.client(DESKTOP).signer_key();
        h.auth().forget(&second);
        // An invitation that was sent twice.
        h.tolerate_inbound_errors();
        let convo = group(&mut h);
        pass(&mut h, 30);
        endorse_desktop(&mut h);
        pass(&mut h, head_start);
        let pax: [ParticipantId; 1] = [h.client(PAX).account()];
        h.client_mut(0)
            .group_remove_participants(&convo, &pax)
            .unwrap();
        settle(&mut h);

        for i in [0, RAYA] {
            assert_eq!(seats(h.client(i), &convo).len(), 2, "after {head_start} s");
        }
        hear_each_other(&mut h, &convo, &[0, RAYA]);
    }
}

#[test]
fn somebody_invited_again_comes_with_both_computers() {
    let names = ["saro", "raya", "pax", "pax"].map(String::from);
    let mut h = TestHarness::with_names(names, |_, _| {});
    let convo = group(&mut h);
    let pax = [h.client(PAX).account()];
    let saro = h.client_mut(0);
    saro.group_remove_participants(&convo, &pax).unwrap();
    settle(&mut h);
    assert!(!h.client(DESKTOP).can_send(&convo));

    h.client_mut(0)
        .group_add_participants(&convo, &pax)
        .unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[0, RAYA, PAX, DESKTOP]);
}

/// Raya is away. That Saro's own desktop has the message doesn't make it delivered.
#[test]
fn only_somebody_elses_computer_makes_a_message_delivered() {
    let names = ["saro", "raya", "pax", "saro"].map(String::from);
    let mut h = TestHarness::with_names(names, |_, _| {});
    let raya = h.client(RAYA).account();
    let convo = h.client_mut(LAPTOP).create_direct_convo_v2(raya).unwrap();
    h.process_until(|h| h.client(RAYA).convo_count() == 1 && h.client(DESKTOP).convo_count() == 1);
    h.close(RAYA);
    let hello = h.client_mut(LAPTOP).send_content(&convo, b"hello").unwrap();
    h.process_until(|h| h.client(DESKTOP).check(&convo, b"hello"));
    for i in 0..3 {
        let text = format!("note {i}");
        h.client_mut(DESKTOP)
            .send_content(&convo, text.as_bytes())
            .unwrap();
        h.process_until(|h| h.client(LAPTOP).check(&convo, text.as_bytes()));
    }
    pass(&mut h, 60);
    assert!(!is_delivered(h.client(LAPTOP), &convo, &hello));

    h.restart(RAYA);
    h.process_until(|h| h.client(RAYA).check(&convo, b"hello"));
    h.client_mut(RAYA).send_content(&convo, b"hi").unwrap();
    h.process_until(|h| is_delivered(h.client(LAPTOP), &convo, &hello));
}

/// Nobody can invite a computer whose key package is gone. The person's other one still joins.
#[test]
fn a_computer_nobody_can_invite_keeps_nobody_out() {
    let names = ["raya", "saro", "pax", "saro"].map(String::from);
    let mut h = TestHarness::with_names(names, |_, _| {});
    let lost = h.client(DESKTOP).signer_key();
    h.registry().unregister(&lost.to_string());
    let convo = group(&mut h);
    hear_each_other(&mut h, &convo, &[0, 1, 2]);
}
