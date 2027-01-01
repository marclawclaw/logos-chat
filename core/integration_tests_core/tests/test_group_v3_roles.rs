//! Renaming a group, its roles, and who may invite.

use std::time::Duration;

use integration_tests_core::{TestClient, TestHarness};
use libchat::test_support::group_v3_wire;
use libchat::{
    ChangeFailure, ChatError, ConvoStatus, GroupChange, InvitePolicy, Observation, ParticipantId,
    Role,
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

/// Saro makes a group with Raya and Pax. Mira stays outside.
fn group() -> (TestHarness<4>, String) {
    let mut h = TestHarness::<4>::new(|_, _| {});
    let members = [h.client(RAYA).account(), h.client(PAX).account()];
    let convo = h
        .saro()
        .create_group_convo_v3(&members, "weekend", "")
        .unwrap();
    h.process_until(|h| h.client(RAYA).convo_count() == 1 && h.client(PAX).convo_count() == 1);
    (h, convo)
}

fn rename(name: &str) -> GroupChange {
    GroupChange::Metadata {
        name: name.into(),
        desc: "trip".into(),
    }
}

fn role(participant: &ParticipantId, role: Role) -> GroupChange {
    GroupChange::Role {
        participant: participant.clone(),
        role,
    }
}

fn name(client: &TestClient, convo: &str) -> String {
    client.convo_metadata(convo).unwrap().name
}

fn admins(client: &TestClient, convo: &str) -> Vec<ParticipantId> {
    client.group_roles(convo).unwrap().admins
}

/// How each change this client asked for ended.
fn settled(client: &TestClient, convo: &str) -> Vec<(GroupChange, Result<(), ChangeFailure>)> {
    client
        .observations(convo)
        .filter_map(|o| match o {
            Observation::ChangeSettled { change, made } => Some((change.clone(), made.clone())),
            _ => None,
        })
        .collect()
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

#[test]
fn the_creator_is_the_admin_and_everybody_may_invite() {
    let (mut h, convo) = group();
    let saro = h.saro().account();
    for i in [SARO, RAYA, PAX] {
        let roles = h.client(i).group_roles(&convo).unwrap();
        assert_eq!(roles.admins, std::slice::from_ref(&saro));
        assert_eq!(roles.invite_policy, InvitePolicy::Everyone);
        assert!(roles.is_enforced);
    }

    let mira = [h.mira().account()];
    h.raya().group_add_participants(&convo, &mira).unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX, MIRA]);
    assert_eq!(admins(h.client(MIRA), &convo), [saro]);
}

#[test]
fn a_rename_reaches_everybody() {
    let (mut h, convo) = group();
    h.saro().group_change(&convo, rename("sailing")).unwrap();
    assert_eq!(
        h.saro().group_pending_changes(&convo).unwrap(),
        [rename("sailing")]
    );
    settle(&mut h);

    for i in [SARO, RAYA, PAX] {
        let client = h.client(i);
        let meta = client.convo_metadata(&convo).unwrap();
        assert_eq!(
            (meta.name.as_str(), meta.desc.as_str()),
            ("sailing", "trip")
        );
        let heard = client.observations(&convo);
        assert_eq!(
            heard
                .filter(|o| matches!(o, Observation::DetailsChanged))
                .count(),
            1
        );
    }
    assert_eq!(h.saro().group_pending_changes(&convo).unwrap(), []);
    assert_eq!(
        settled(h.client(SARO), &convo),
        [(rename("sailing"), Ok(()))]
    );
    // One who joins later gets the new name and the roles.
    let mira = [h.mira().account()];
    h.pax().group_add_participants(&convo, &mira).unwrap();
    settle(&mut h);
    assert_eq!(name(h.client(MIRA), &convo), "sailing");
    assert!(h.client(MIRA).group_roles(&convo).unwrap().is_enforced);
}

/// Whichever commit wins, both changes happen in the end.
#[test]
fn a_rename_and_an_invite_at_once_both_end_somewhere() {
    for _ in 0..8 {
        let (mut h, convo) = group();
        let mira = h.mira().account();
        h.saro().group_change(&convo, rename("sailing")).unwrap();
        h.raya()
            .group_add_participants(&convo, std::slice::from_ref(&mira))
            .unwrap();
        settle(&mut h);
        settle(&mut h);

        for i in [SARO, RAYA, PAX] {
            assert_eq!(name(h.client(i), &convo), "sailing");
        }
        assert_eq!(
            settled(h.client(SARO), &convo),
            [(rename("sailing"), Ok(()))]
        );
        let has_lost = h
            .client(RAYA)
            .observations(&convo)
            .any(|o| matches!(o, Observation::InviteLost(who) if who[0].participant_id == mira));
        assert!(!has_lost);
        hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX, MIRA]);
    }
}

/// Raya invites as Saro leaves invites to the admins. If hers loses it can't be made again, and she
/// learns that.
#[test]
fn an_invite_the_roles_forbid_by_now_is_given_up() {
    for _ in 0..8 {
        let (mut h, convo) = group();
        let mira = h.mira().account();
        h.saro()
            .group_change(&convo, GroupChange::InvitePolicy(InvitePolicy::Admins))
            .unwrap();
        h.raya()
            .group_add_participants(&convo, std::slice::from_ref(&mira))
            .unwrap();
        settle(&mut h);
        settle(&mut h);

        let lost = h
            .client(RAYA)
            .observations(&convo)
            .filter(|o| matches!(o, Observation::InviteLost(who) if who[0].participant_id == mira))
            .count();
        let joined = h.client(MIRA).convo_count();
        assert_eq!(lost + joined, 1, "lost {lost}, joined {joined}");
    }
}

#[test]
fn two_renames_at_once_end_in_one_name() {
    let (mut h, convo) = group();
    let raya = h.raya().account();
    h.saro()
        .group_change(&convo, role(&raya, Role::Admin))
        .unwrap();
    settle(&mut h);
    h.saro().group_change(&convo, rename("sailing")).unwrap();
    h.raya().group_change(&convo, rename("hiking")).unwrap();
    settle(&mut h);
    settle(&mut h);

    let agreed = name(h.client(SARO), &convo);
    assert!(["sailing", "hiking"].contains(&agreed.as_str()));
    for i in [RAYA, PAX] {
        assert_eq!(name(h.client(i), &convo), agreed);
    }
    for i in [SARO, RAYA] {
        let (_, made) = settled(h.client(i), &convo).pop().unwrap();
        assert_eq!(made, Ok(()));
    }
}

#[test]
fn a_newer_change_replaces_an_older_one_that_waits() {
    let (mut h, convo) = group();
    h.saro().group_change(&convo, rename("sailing")).unwrap();
    // Back to the name it has now, while the change away from it is on its way.
    h.saro()
        .group_change(
            &convo,
            GroupChange::Metadata {
                name: "weekend".into(),
                desc: String::new(),
            },
        )
        .unwrap();
    settle(&mut h);
    settle(&mut h);
    for i in [SARO, RAYA, PAX] {
        assert_eq!(name(h.client(i), &convo), "weekend");
    }
    assert_eq!(settled(h.client(SARO), &convo).len(), 1);
}

#[test]
fn only_an_admin_may() {
    let (mut h, convo) = group();
    let (saro, raya, mira) = (h.saro().account(), h.raya().account(), h.mira().account());
    for change in [
        rename("mine"),
        role(&raya, Role::Admin),
        GroupChange::InvitePolicy(InvitePolicy::Admins),
    ] {
        let refused = h.raya().group_change(&convo, change);
        assert!(matches!(refused, Err(ChatError::NotAnAdmin)));
    }
    let refused = h.raya().group_remove_participants(&convo, &[saro]);
    assert!(matches!(refused, Err(ChatError::NotAnAdmin)));

    let admins_only = GroupChange::InvitePolicy(InvitePolicy::Admins);
    h.saro().group_change(&convo, admins_only).unwrap();
    settle(&mut h);
    let refused = h
        .raya()
        .group_add_participants(&convo, std::slice::from_ref(&mira));
    assert!(matches!(refused, Err(ChatError::NotAnAdmin)));

    h.saro()
        .group_change(&convo, role(&raya, Role::Admin))
        .unwrap();
    settle(&mut h);
    h.raya().group_add_participants(&convo, &[mira]).unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX, MIRA]);
}

#[test]
fn a_group_keeps_an_admin() {
    let (mut h, convo) = group();
    let (saro, raya) = (h.saro().account(), h.raya().account());
    let step_down = role(&saro, Role::Member);
    let refused = h.saro().group_change(&convo, step_down.clone());
    assert!(matches!(refused, Err(ChatError::LastAdmin)));
    let refused = h
        .saro()
        .group_change(&convo, role(&b"nobody".as_slice().into(), Role::Admin));
    assert!(matches!(refused, Err(ChatError::NotAGroupMember)));

    h.saro()
        .group_change(&convo, role(&raya, Role::Admin))
        .unwrap();
    settle(&mut h);
    h.saro().group_change(&convo, step_down).unwrap();
    settle(&mut h);
    for i in [SARO, RAYA, PAX] {
        assert_eq!(admins(h.client(i), &convo), std::slice::from_ref(&raya));
    }
}

/// Pax's client ignores the roles. The others refuse each commit, stay together and stay healthy,
/// and Pax can come back.
#[test]
fn a_forged_commit_is_refused() {
    type Forge = fn(&mut TestHarness<4>, &str);
    let forgeries: [(&str, Forge); 6] = [
        ("a removal", |h, convo| {
            let raya = [h.raya().account()];
            h.pax().group_remove_participants(convo, &raya).unwrap();
        }),
        ("the removal of an admin", |h, convo| {
            let saro = [h.saro().account()];
            h.pax().group_remove_participants(convo, &saro).unwrap();
        }),
        ("a rename", |h, convo| {
            h.pax().group_change(convo, rename("mine")).unwrap();
        }),
        ("a role", |h, convo| {
            let pax = h.pax().account();
            h.pax()
                .group_change(convo, role(&pax, Role::Admin))
                .unwrap();
        }),
        ("an invite", |h, convo| {
            let mira = [h.mira().account()];
            h.pax().group_add_participants(convo, &mira).unwrap();
        }),
        ("a removal dressed as a repair", |h, convo| {
            let raya = h.raya().signer_key();
            h.pax().group_force_readd(convo, &raya).unwrap();
        }),
    ];
    for (what, forge) in forgeries {
        let (mut h, convo) = group();
        h.tolerate_inbound_errors();
        let admins_only = GroupChange::InvitePolicy(InvitePolicy::Admins);
        h.saro().group_change(&convo, admins_only).unwrap();
        settle(&mut h);
        let saro = h.saro().account();

        h.pax().group_ignore_roles(&convo).unwrap();
        forge(&mut h, &convo);
        settle(&mut h);
        // Packets from Pax's branch tell nobody that it is ahead.
        h.pax().send_content(&convo, b"follow me").unwrap();
        h.process(Duration::from_secs(5));

        for i in [SARO, RAYA] {
            let client = h.client(i);
            assert_eq!(client.group_signers(&convo).unwrap().len(), 3, "{what}");
            assert_eq!(name(client, &convo), "weekend", "{what}");
            assert_eq!(
                admins(client, &convo),
                std::slice::from_ref(&saro),
                "{what}"
            );
            let status = client.convo_status(&convo).unwrap();
            assert_eq!(status, ConvoStatus::Healthy, "{what}");
        }
        hear_each_other(&mut h, &convo, &[SARO, RAYA]);

        // The group moves on, which shows Pax that it is alone.
        h.saro().group_change(&convo, rename("sailing")).unwrap();
        settle(&mut h);
        if !["a rename", "a role"].contains(&what) {
            // The others changed who Pax counts, so he may count his branch the bigger one.
            continue;
        }
        hear_each_other(&mut h, &convo, &[SARO, RAYA]);
        assert_eq!(
            h.client(PAX).convo_status(&convo).unwrap(),
            ConvoStatus::NeedsRepair,
            "{what}"
        );
        assert_eq!(h.pax().group_request_readd(&convo).unwrap(), 1, "{what}");
        settle(&mut h);
        hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX]);
        assert_eq!(name(h.client(PAX), &convo), "sailing", "{what}");
    }
}

/// Raya, the one admin, falls off the branch Saro and Pax are on. Whoever answers her is no admin.
#[test]
fn a_member_who_is_no_admin_repairs() {
    let (mut h, convo) = group();
    let (saro, raya) = (h.saro().account(), h.raya().account());
    h.saro()
        .group_change(&convo, role(&raya, Role::Admin))
        .unwrap();
    settle(&mut h);
    h.saro()
        .group_change(&convo, role(&saro, Role::Member))
        .unwrap();
    settle(&mut h);

    h.tolerate_inbound_errors();
    let mira = [h.mira().account()];
    for i in [SARO, RAYA] {
        h.client_mut(i)
            .ds()
            .reject_publishes(|e| group_v3_wire::is_commit(&e.data));
        h.client_mut(i)
            .group_add_participants(&convo, &mira)
            .unwrap();
    }
    // Each finalizes its own add, then Pax hears Saro's first and follows it.
    settle(&mut h);
    h.saro().ds().accept_all_publishes();
    settle(&mut h);
    h.raya().ds().accept_all_publishes();
    hear_each_other(&mut h, &convo, &[SARO, PAX]);
    settle(&mut h);

    assert!(h.raya().group_request_readd(&convo).unwrap() > 0);
    settle(&mut h);
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA]);
    assert_eq!(admins(h.client(SARO), &convo), [raya]);
}

/// Saro demotes Raya while her rename is under way. She either makes it first or hears why not.
#[test]
fn a_change_by_someone_no_longer_an_admin_is_reported() {
    for _ in 0..4 {
        let (mut h, convo) = group();
        let raya = h.raya().account();
        h.saro()
            .group_change(&convo, role(&raya, Role::Admin))
            .unwrap();
        settle(&mut h);
        h.saro()
            .group_change(&convo, role(&raya, Role::Member))
            .unwrap();
        h.raya().group_change(&convo, rename("sailing")).unwrap();
        settle(&mut h);
        settle(&mut h);

        let [(_, made)] = settled(h.client(RAYA), &convo).try_into().unwrap();
        let expected = match name(h.client(PAX), &convo).as_str() {
            "sailing" => Ok(()),
            _ => Err(ChangeFailure::NotAnAdmin),
        };
        assert_eq!(made, expected);
        assert_eq!(admins(h.client(PAX), &convo), [h.saro().account()]);
    }
}

/// Mira's client knows no roles, as the original's doesn't. She joins, reads, and follows changes.
/// While she is there the others follow what she commits too, rather than split from her.
#[test]
fn a_client_without_roles_takes_part() {
    let (mut h, convo) = group();
    h.mira().register_keypackage_without_roles().unwrap();
    let (raya, mira) = (h.raya().account(), h.mira().account());

    let invite = std::slice::from_ref(&mira);
    let refused = h.raya().group_add_participants(&convo, invite);
    assert!(matches!(refused, Err(ChatError::InviteNeedsAdmin)));
    h.saro().group_add_participants(&convo, invite).unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX, MIRA]);
    assert!(!h.client(SARO).group_roles(&convo).unwrap().is_enforced);

    h.saro().group_change(&convo, rename("sailing")).unwrap();
    settle(&mut h);
    assert_eq!(name(h.client(MIRA), &convo), "sailing");

    // Our own client holds itself to the roles all the same.
    let refused = h
        .pax()
        .group_remove_participants(&convo, std::slice::from_ref(&raya));
    assert!(matches!(refused, Err(ChatError::NotAnAdmin)));
    h.mira().group_ignore_roles(&convo).unwrap();
    h.mira().group_remove_participants(&convo, &[raya]).unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, PAX, MIRA]);
    assert_eq!(h.client(SARO).group_signers(&convo).unwrap().len(), 3);

    // Without her the roles bind again.
    h.saro().group_remove_participants(&convo, &[mira]).unwrap();
    settle(&mut h);
    assert!(h.client(PAX).group_roles(&convo).unwrap().is_enforced);
}

/// Pax's altered client can't loosen the roles by bringing in a client that knows none.
#[test]
fn a_member_cannot_bring_in_a_client_without_roles() {
    let (mut h, convo) = group();
    h.tolerate_inbound_errors();
    h.mira().register_keypackage_without_roles().unwrap();
    let mira = [h.mira().account()];
    h.pax().group_ignore_roles(&convo).unwrap();
    h.pax().group_add_participants(&convo, &mira).unwrap();
    settle(&mut h);
    assert!(h.client(SARO).group_roles(&convo).unwrap().is_enforced);
    assert_eq!(h.client(SARO).group_signers(&convo).unwrap().len(), 3);
    hear_each_other(&mut h, &convo, &[SARO, RAYA]);
}

/// A group of the original's has no roles until somebody sets some.
#[test]
fn a_group_without_roles_is_in_everybodys_hands() {
    let mut h = TestHarness::<4>::new(|_, _| {});
    let members = [h.raya().account(), h.pax().account()];
    let convo = h
        .saro()
        .create_group_convo_v3_without_roles(&members, "weekend", "")
        .unwrap();
    h.process_until(|h| h.client(RAYA).convo_count() == 1 && h.client(PAX).convo_count() == 1);
    assert_eq!(admins(h.client(RAYA), &convo).len(), 3);

    h.raya().group_change(&convo, rename("sailing")).unwrap();
    settle(&mut h);
    assert_eq!(name(h.client(SARO), &convo), "sailing");
    assert_eq!(admins(h.client(SARO), &convo).len(), 3);

    let saro = h.saro().account();
    h.raya()
        .group_change(&convo, role(&saro, Role::Member))
        .unwrap();
    settle(&mut h);
    let roles = h.client(PAX).group_roles(&convo).unwrap();
    assert_eq!(roles.role_of(&saro), Role::Member);
    assert_eq!(roles.admins.len(), 2);
    assert!(roles.is_enforced);
}

#[test]
fn an_admin_who_was_removed_comes_back_as_a_member() {
    let (mut h, convo) = group();
    let (saro, raya) = (h.saro().account(), h.raya().account());
    h.saro()
        .group_change(&convo, role(&raya, Role::Admin))
        .unwrap();
    settle(&mut h);
    h.saro()
        .group_remove_participants(&convo, std::slice::from_ref(&raya))
        .unwrap();
    settle(&mut h);
    // Pax is no admin, and may take the stale entry off with his invite.
    h.pax()
        .group_add_participants(&convo, std::slice::from_ref(&raya))
        .unwrap();
    settle(&mut h);
    hear_each_other(&mut h, &convo, &[SARO, RAYA, PAX]);
    for i in [SARO, RAYA, PAX] {
        assert_eq!(admins(h.client(i), &convo), std::slice::from_ref(&saro));
    }
}

/// The fourth client holds a key listed under Saro's account. Only an admin may seat it: it is one.
/// Saro is the admin, and the fourth client claims to be his other installation. His account says
/// nothing of it. What happens once it does is in `test_devices.rs`.
#[test]
fn nobody_seats_an_admins_installation_without_the_accounts_word() {
    let names = ["saro", "raya", "pax", "saro"].map(String::from);
    let mut h = TestHarness::<4>::with_names(names, |_, _| {});
    let (saro, claimant) = (h.saro().account(), h.mira().signer_key());
    h.auth().forget(&claimant);
    let members = [h.raya().account(), h.pax().account()];
    let convo = h.saro().create_group_convo_v3(&members, "", "").unwrap();
    h.process_until(|h| h.client(RAYA).convo_count() == 1 && h.client(PAX).convo_count() == 1);
    h.tolerate_inbound_errors();

    let claimants = std::slice::from_ref(&claimant);
    let refused = h.raya().group_add_signers(&convo, claimants);
    assert!(matches!(refused, Err(ChatError::NotAnAdmin)));
    h.pax().group_ignore_roles(&convo).unwrap();
    h.pax().group_add_signers(&convo, claimants).unwrap();
    settle(&mut h);
    assert_eq!(h.client(RAYA).group_signers(&convo).unwrap().len(), 3);

    h.auth().endorse(saro.clone(), claimant);
    h.saro().group_add_participants(&convo, &[saro]).unwrap();
    settle(&mut h);
    assert_eq!(h.client(RAYA).group_signers(&convo).unwrap().len(), 4);
}

#[test]
fn roles_and_a_waiting_change_survive_a_restart() {
    let (mut h, convo) = group();
    let raya = h.raya().account();
    h.saro()
        .group_change(&convo, role(&raya, Role::Admin))
        .unwrap();
    settle(&mut h);
    h.saro().group_change(&convo, rename("sailing")).unwrap();
    for i in [SARO, RAYA, PAX] {
        h.restart(i);
    }
    assert_eq!(
        h.saro().group_pending_changes(&convo).unwrap(),
        [rename("sailing")]
    );
    settle(&mut h);
    settle(&mut h);
    for i in [SARO, RAYA, PAX] {
        assert_eq!(name(h.client(i), &convo), "sailing");
        assert_eq!(admins(h.client(i), &convo).len(), 2);
    }
    assert_eq!(
        settled(h.client(SARO), &convo),
        [(rename("sailing"), Ok(()))]
    );
}

#[test]
fn a_direct_conversation_has_no_roles() {
    let mut h = TestHarness::<2>::new(|_, _| {});
    let raya = h.raya().account();
    let convo = h.saro().create_direct_convo_v2(raya).unwrap();
    h.process_until(|h| h.raya().convo_count() == 1);
    for i in [SARO, RAYA] {
        assert!(h.client(i).group_roles(&convo).is_err());
        let refused = h.client_mut(i).group_change(&convo, rename("mine"));
        assert!(matches!(refused, Err(ChatError::UnsupportedFunction(..))));
    }
}
