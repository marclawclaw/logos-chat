//! Leaving a group for good, and being told that it is over.

use std::time::Duration;

use integration_tests_core::{TestClient, TestHarness};
use libchat::test_support::group_v3_wire;
use libchat::{
    ChangeFailure, ChatError, ConvoStatus, GroupChange, InvitePolicy, Observation, Role,
};

const SARO: usize = 0;
const RAYA: usize = 1;
const PAX: usize = 2;
const MIRA: usize = 3;

fn settle<const N: usize>(h: &mut TestHarness<N>) {
    for _ in 0..125 {
        h.process(Duration::from_secs(1));
    }
}

/// The first client makes a group with the others named.
fn group_with<const N: usize>(h: &mut TestHarness<N>, others: &[usize]) -> String {
    let members: Vec<_> = others.iter().map(|&i| h.client(i).account()).collect();
    let convo = h
        .client_mut(SARO)
        .create_group_convo_v3(&members, "weekend", "")
        .unwrap();
    h.process_until(|h| others.iter().all(|&i| h.client(i).convo_count() == 1));
    convo
}

fn group() -> (TestHarness<4>, String) {
    let mut h = TestHarness::<4>::new(|_, _| {});
    let convo = group_with(&mut h, &[RAYA, PAX]);
    (h, convo)
}

fn seats(client: &TestClient, convo: &str) -> usize {
    client.group_signers(convo).unwrap().len()
}

fn is_listening(client: &TestClient, convo: &str) -> bool {
    let address = group_v3_wire::delivery_address(convo);
    client.delivery_addresses().contains(&address)
}

/// How often the app was told that the conversation is closed.
fn closings(client: &TestClient, convo: &str) -> usize {
    client
        .observations(convo)
        .filter(|o| matches!(o, Observation::StatusChanged(ConvoStatus::Closed)))
        .count()
}

fn hear_each_other<const N: usize>(h: &mut TestHarness<N>, convo: &str, who: &[usize]) {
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

fn is_out(client: &TestClient, convo: &str) {
    assert_eq!(client.convo_status(convo).unwrap(), ConvoStatus::Closed);
    assert!(!client.can_send(convo));
    assert!(!is_listening(client, convo));
}

#[test]
fn a_member_leaves_for_good() {
    let (mut h, convo) = group();
    h.raya().group_leave(&convo).unwrap();

    // To the app it is over at once.
    assert!(h.raya().has_left(&convo).unwrap());
    assert!(!h.raya().can_send(&convo));
    assert!(h.raya().send_content(&convo, b"one more").is_err());
    assert_eq!(h.raya().convo_status(&convo).unwrap(), ConvoStatus::Closed);
    h.saro().send_content(&convo, b"gone?").unwrap();

    settle(&mut h);
    settle(&mut h);
    for i in [SARO, PAX] {
        assert_eq!(seats(h.client(i), &convo), 2);
        assert!(!h.client(i).has_left(&convo).unwrap());
    }
    is_out(h.client(RAYA), &convo);
    assert!(!h.client(RAYA).check(&convo, b"gone?"));
    assert_eq!(closings(h.client(RAYA), &convo), 1);
    assert_eq!(h.pending_wakeups(RAYA, &convo), 0);
    hear_each_other(&mut h, &convo, &[SARO, PAX]);
}

/// Saro, the one admin, is away, so somebody who is no admin answers. Whoever Raya names, the
/// other acts when that one is away too.
#[test]
fn another_member_steps_in_for_one_who_is_away() {
    for away in [SARO, PAX] {
        let (mut h, convo) = group();
        // Raya heard the one who is away last, so she names them.
        h.client_mut(away).send_content(&convo, b"bye").unwrap();
        h.process_until(|h| h.client(RAYA).check(&convo, b"bye"));
        h.close(away);
        h.raya().group_leave(&convo).unwrap();
        for _ in 0..3 {
            settle(&mut h);
        }
        is_out(h.client(RAYA), &convo);
        let there = if away == SARO { PAX } else { SARO };
        assert_eq!(seats(h.client(there), &convo), 2);
    }
}

#[test]
fn one_member_answers() {
    let (mut h, convo) = group();
    settle(&mut h);
    let mut wire = h.saro().ds().new_consumer();
    libchat::DeliveryService::subscribe(&mut wire, &group_v3_wire::delivery_address(&convo))
        .unwrap();
    h.raya().group_leave(&convo).unwrap();
    for _ in 0..3 {
        settle(&mut h);
    }
    // The commit that made the group, in epoch 0, may go out again meanwhile.
    let commits = std::iter::from_fn(|| wire.poll())
        .filter_map(|(data, _)| group_v3_wire::commit(&data))
        .filter(|(epoch, _)| *epoch > 0)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(commits.len(), 1);
}

/// Raya asks at the moment the group moves on, so nobody reads her request.
#[test]
fn a_leaver_the_group_moved_past_asks_again() {
    let (mut h, convo) = group();
    settle(&mut h);
    let rename = GroupChange::Metadata {
        name: "sailing".into(),
        desc: String::new(),
    };
    h.saro().group_change(&convo, rename).unwrap();
    h.process(Duration::ZERO);
    let is_first = |envelope: &libchat::AddressedEnvelope| !envelope.data.is_empty();
    h.raya().ds().reject_publishes(is_first);
    h.raya().group_leave(&convo).unwrap();
    settle(&mut h);
    h.raya().ds().accept_all_publishes();
    for _ in 0..3 {
        settle(&mut h);
    }
    is_out(h.client(RAYA), &convo);
    assert_eq!(seats(h.client(SARO), &convo), 2);
}

#[test]
fn the_last_admin_names_another_first() {
    let (mut h, convo) = group();
    let raya = h.raya().account();
    assert!(matches!(
        h.saro().group_leave(&convo),
        Err(ChatError::LastAdmin)
    ));
    assert!(h.saro().can_send(&convo));
    let change = GroupChange::Role {
        participant: raya.clone(),
        role: Role::Admin,
    };
    h.saro().group_change(&convo, change).unwrap();
    settle(&mut h);
    h.saro().group_leave(&convo).unwrap();
    for _ in 0..3 {
        settle(&mut h);
    }
    is_out(h.client(SARO), &convo);
    for i in [RAYA, PAX] {
        let roles = h.client(i).group_roles(&convo).unwrap();
        assert_eq!(roles.admins, std::slice::from_ref(&raya));
    }

    // Invited again he is an ordinary member, whoever invites him.
    h.tolerate_inbound_errors();
    let saro = [h.saro().account()];
    h.pax().group_add_participants(&convo, &saro).unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX]);
    assert_eq!(h.saro().group_roles(&convo).unwrap().admins, [raya]);
}

#[test]
fn the_last_member_closes_the_group() {
    let mut h = TestHarness::<1>::new(|_, _| {});
    let convo = h.saro().create_group_convo_v3(&[], "weekend", "").unwrap();
    h.saro().group_leave(&convo).unwrap();
    h.process(Duration::from_secs(3));
    h.process(Duration::from_secs(3));
    is_out(h.client(SARO), &convo);
    assert_eq!(h.pending_wakeups(SARO, &convo), 0);
}

/// Raya leaves, is invited again and takes part. Her old request, still in the store, is worth
/// nothing: nobody can use it to remove her.
#[test]
fn a_leaver_can_be_invited_again() {
    let (mut h, convo) = group();
    let raya = [h.raya().account()];
    h.raya().group_leave(&convo).unwrap();
    settle(&mut h);
    settle(&mut h);
    is_out(h.client(RAYA), &convo);

    h.tolerate_inbound_errors();
    h.saro().group_add_participants(&convo, &raya).unwrap();
    for _ in 0..3 {
        settle(&mut h);
    }
    assert!(h.raya().can_send(&convo));
    assert!(!h.raya().has_left(&convo).unwrap());
    assert!(is_listening(h.client(RAYA), &convo));
    assert_eq!(h.raya().convo_status(&convo).unwrap(), ConvoStatus::Healthy);
    assert_eq!(h.pending_wakeups(RAYA, &convo), 1);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX]);

    h.raya().group_leave(&convo).unwrap();
    settle(&mut h);
    settle(&mut h);
    is_out(h.client(RAYA), &convo);
    assert_eq!(seats(h.client(PAX), &convo), 2);
}

/// Clients 1 and 3 are two installations of Raya's.
#[test]
fn every_installation_leaves() {
    let names = ["saro", "raya", "pax", "raya"].map(String::from);
    for is_second_away in [false, true] {
        let mut h = TestHarness::<4>::with_names(names.clone(), |_, _| {});
        let members = [h.raya().account(), h.pax().account()];
        let convo = h.saro().create_group_convo_v3(&members, "", "").unwrap();
        h.process_until(|h| (1..4).all(|i| h.client(i).convo_count() == 1));
        assert_eq!(seats(h.client(SARO), &convo), 4);

        if is_second_away {
            h.close(MIRA);
        }
        h.raya().group_leave(&convo).unwrap();
        settle(&mut h);
        settle(&mut h);
        for i in [SARO, PAX] {
            assert_eq!(seats(h.client(i), &convo), 2);
        }
        is_out(h.client(RAYA), &convo);
        if !is_second_away {
            is_out(h.client(MIRA), &convo);
            assert!(h.client(MIRA).has_left(&convo).unwrap());
        }
        hear_each_other(&mut h, &convo, &[SARO, PAX]);
    }
}

/// Everyone restarts between the request and its answer, and the leaver once more after it.
#[test]
fn leaving_survives_a_restart() {
    let (mut h, convo) = group();
    h.raya().group_leave(&convo).unwrap();
    h.process(Duration::ZERO);
    for i in [SARO, RAYA, PAX] {
        h.restart(i);
    }
    assert!(h.raya().has_left(&convo).unwrap());
    assert!(!h.raya().can_send(&convo));
    for _ in 0..4 {
        settle(&mut h);
    }
    for i in [SARO, PAX] {
        assert_eq!(seats(h.client(i), &convo), 2);
    }
    is_out(h.client(RAYA), &convo);

    h.restart(RAYA);
    h.process(Duration::from_secs(3));
    h.process(Duration::from_secs(3));
    is_out(h.client(RAYA), &convo);
    assert!(h.client(RAYA).has_left(&convo).unwrap());
    assert_eq!(closings(h.client(RAYA), &convo), 1, "told again once");
    assert_eq!(h.pending_wakeups(RAYA, &convo), 0);

    h.tolerate_inbound_errors();
    let raya = [h.raya().account()];
    h.saro().group_add_participants(&convo, &raya).unwrap();
    settle(&mut h);
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX]);
}

#[test]
fn a_removed_member_hears_of_it_and_again_after_a_restart() {
    let (mut h, convo) = group();
    let raya = h.raya().account();
    // What she still wanted to change is given up, and said so.
    let admin = GroupChange::Role {
        participant: raya.clone(),
        role: Role::Admin,
    };
    h.saro().group_change(&convo, admin).unwrap();
    settle(&mut h);
    h.saro().group_remove_participants(&convo, &[raya]).unwrap();
    h.process(Duration::ZERO);
    h.process(Duration::ZERO);
    let policy = GroupChange::InvitePolicy(InvitePolicy::Admins);
    h.raya().group_change(&convo, policy.clone()).unwrap();
    settle(&mut h);

    is_out(h.client(RAYA), &convo);
    assert!(!h.client(RAYA).has_left(&convo).unwrap());
    assert_eq!(closings(h.client(RAYA), &convo), 1);
    let given_up = h.client(RAYA).observations(&convo).any(|o| {
        matches!(o, Observation::ChangeSettled { change, made: Err(ChangeFailure::Closed) }
            if *change == policy)
    });
    assert!(given_up);

    h.restart(RAYA);
    h.process(Duration::from_secs(3));
    h.process(Duration::from_secs(3));
    is_out(h.client(RAYA), &convo);
    assert_eq!(closings(h.client(RAYA), &convo), 1);
}

/// Mira's client knows no roles, as the original's doesn't. She reads on past the request and the
/// removal. Left alone with her, Saro is out at once, and she goes on seeing him.
#[test]
fn a_client_without_roles_gets_past_a_leaver() {
    let (mut h, convo) = group();
    h.mira().register_keypackage_without_roles().unwrap();
    let mira = [h.mira().account()];
    h.saro().group_add_participants(&convo, &mira).unwrap();
    settle(&mut h);

    h.pax().group_leave(&convo).unwrap();
    settle(&mut h);
    settle(&mut h);
    is_out(h.client(PAX), &convo);
    assert_eq!(seats(h.client(MIRA), &convo), 3);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, MIRA]);

    h.raya().group_leave(&convo).unwrap();
    settle(&mut h);
    settle(&mut h);
    let mira_admin = GroupChange::Role {
        participant: h.mira().account(),
        role: Role::Admin,
    };
    h.saro().group_change(&convo, mira_admin).unwrap();
    settle(&mut h);
    h.saro().group_leave(&convo).unwrap();
    h.process(Duration::from_secs(3));
    h.process(Duration::from_secs(3));
    is_out(h.client(SARO), &convo);
    assert_eq!(seats(h.client(MIRA), &convo), 2);
}

#[test]
fn a_direct_conversation_cannot_be_left() {
    let mut h = TestHarness::<2>::new(|_, _| {});
    let raya = h.raya().account();
    let convo = h.saro().create_direct_convo_v2(raya).unwrap();
    h.process_until(|h| h.raya().convo_count() == 1);
    for i in [SARO, RAYA] {
        let refused = h.client_mut(i).group_leave(&convo);
        assert!(matches!(refused, Err(ChatError::UnsupportedFunction(..))));
    }
}
