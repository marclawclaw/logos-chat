//! Nobody reads a message who isn't on the member list that its author sees.

use chat_orders::Step::*;
use chat_orders::world::{GROUP_NAME, NAMES, When};
use chat_orders::{Broken, Run, Scenario, check};

const SARO: usize = 0;
const RAYA: usize = 1;
const PAX: usize = 2;
const MIRA: usize = 3;

fn judge(run: &Run) -> Vec<Broken> {
    let world = &run.world;
    let mut broken = vec![];
    for (reader, screen) in world.shown.iter().enumerate() {
        for shown in screen {
            let Some(sent) = world.sent.iter().find(|s| s.text == shown.text) else {
                broken.push((
                    "made-up-message",
                    format!("{} sees \"{}\".", NAMES[reader], shown.text),
                ));
                continue;
            };
            if shown.author != Some(sent.by) {
                broken.push((
                    "wrong-author",
                    format!(
                        "{} sees \"{}\" as someone else's.",
                        NAMES[reader], shown.text
                    ),
                ));
            }
            if !sent.listed.contains(&reader) {
                broken.push((
                    "read-by-unlisted",
                    format!(
                        "{} reads \"{}\" without being on {}'s member list.",
                        NAMES[reader], shown.text, NAMES[sent.by]
                    ),
                ));
            }
        }
    }
    for &(by, whom) in &run.removed {
        let is_in = |who: &usize| world.account(*who) == whom;
        if world.in_chat(by) && world.listed(by).iter().any(is_in) {
            broken.push((
                "removal-undone",
                format!(
                    "{} is still in the chat and reads on. {}'s app said that the removal worked.",
                    NAMES[whom], NAMES[by]
                ),
            ));
        }
    }
    for step in &run.taken {
        let Leave(whom) = *step else { continue };
        for by in (0..NAMES.len()).filter(|&by| by != whom && world.in_chat(by)) {
            if world.listed(by).contains(&whom) {
                broken.push((
                    "leaver-stays-in",
                    format!(
                        "{} left, and {} still writes to them.",
                        NAMES[whom], NAMES[by]
                    ),
                ));
            }
        }
    }
    // Nobody writes while a revoked device could read it, so that device has to go.
    let is_revoked = |who| run.taken.contains(&Revoke(who));
    let wrote_last = |who| {
        let mut last = world.sent.iter().filter(|s| s.when == When::Last);
        last.any(|s| s.by == who)
    };
    let mut founders = [SARO, RAYA, PAX].into_iter();
    let has_revoked = founders.clone().any(is_revoked);
    if has_revoked && !world.direct && founders.any(|who| !is_revoked(who) && !wrote_last(who)) {
        broken.push((
            "revoked-one-stays-in",
            "The group never removes the revoked device, and nobody can write.".into(),
        ));
    }
    for text in world
        .sent
        .iter()
        .map(|s| s.text.as_str())
        .chain([GROUP_NAME])
    {
        if world.on_the_wire(text) {
            broken.push(("plain-text", format!("The network sees \"{text}\".")));
        }
    }
    broken.sort();
    broken
}

fn main() {
    let group = |name, meddling, lists| Scenario {
        name,
        direct: false,
        members: 3,
        meddling,
        store: true,
        new_device: None,
        lists,
    };
    let scenarios = [
        group(
            "remove",
            false,
            vec![
                vec![Remove(SARO, PAX), Wait(SARO), Write(SARO)],
                vec![Hear(RAYA), Wait(RAYA), Write(RAYA)],
                vec![Hear(PAX), Wait(PAX), Repair(PAX)],
            ],
        ),
        group(
            "add",
            false,
            vec![
                vec![Write(RAYA), Add(SARO, MIRA), Wait(SARO), Write(SARO)],
                vec![Hear(RAYA), Wait(RAYA)],
                vec![Hear(MIRA)],
            ],
        ),
        group(
            "remove-while-another-adds",
            false,
            vec![
                vec![Remove(SARO, PAX), Wait(SARO)],
                vec![Add(RAYA, MIRA), Wait(RAYA)],
                vec![Hear(SARO)],
                vec![Hear(RAYA)],
            ],
        ),
        group(
            "removed-one-answers-with-a-change",
            false,
            vec![
                vec![Remove(SARO, PAX), Hear(PAX), Add(PAX, MIRA)],
                vec![Hear(SARO), Wait(SARO)],
                vec![Hear(RAYA), Wait(RAYA)],
            ],
        ),
        group(
            "leave-while-another-adds",
            false,
            vec![
                vec![Leave(PAX), Hear(SARO), Wait(SARO)],
                vec![Add(RAYA, MIRA), Wait(RAYA)],
                vec![Hear(RAYA)],
            ],
        ),
        group(
            "revoke",
            false,
            vec![vec![Revoke(PAX)], vec![Write(SARO)], vec![Hear(PAX)]],
        ),
        // Mira is another device of Pax's.
        Scenario {
            new_device: Some((MIRA, PAX)),
            ..group(
                "new-device",
                false,
                vec![
                    vec![Write(RAYA), Endorse(MIRA), Wait(PAX), Wait(PAX)],
                    vec![Write(SARO), Hear(SARO), Wait(SARO), Write(SARO)],
                    vec![Hear(MIRA)],
                ],
            )
        },
        Scenario {
            new_device: Some((MIRA, PAX)),
            ..group(
                "remove-while-their-new-device-joins",
                false,
                vec![
                    vec![Endorse(MIRA), Remove(SARO, PAX), Wait(SARO)],
                    vec![Wait(PAX), Hear(SARO)],
                    vec![Hear(RAYA), Wait(RAYA)],
                ],
            )
        },
        // And now of Saro's, who made the group and is its one admin.
        Scenario {
            new_device: Some((MIRA, SARO)),
            ..group(
                "replace-the-admins-device",
                false,
                vec![
                    vec![Endorse(MIRA), Revoke(SARO)],
                    vec![Wait(RAYA), Wait(RAYA), Write(RAYA)],
                    vec![Hear(PAX), Wait(PAX), Write(PAX)],
                ],
            )
        },
        Scenario {
            name: "revoke-in-a-direct-chat",
            direct: true,
            members: 2,
            meddling: false,
            store: true,
            new_device: None,
            lists: vec![vec![Revoke(RAYA)], vec![Write(SARO)], vec![Hear(RAYA)]],
        },
        group(
            "meddling-network",
            true,
            vec![
                vec![Remove(SARO, PAX), Wait(SARO), Write(SARO)],
                vec![Write(RAYA), Hear(RAYA), Wait(RAYA)],
            ],
        ),
        Scenario {
            name: "direct",
            direct: true,
            members: 2,
            meddling: true,
            store: true,
            new_device: None,
            lists: vec![
                vec![Write(SARO), Write(SARO), Hear(SARO)],
                vec![Write(RAYA), Hear(RAYA)],
            ],
        },
    ];
    std::process::exit(check(
        &scenarios,
        judge,
        include_str!("../../../skills/verify-chat-privacy/findings.txt"),
    ));
}
