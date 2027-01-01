//! Everybody on the member list that an author sees gets the message, once and in order.

use std::collections::BTreeSet;

use chat_orders::Step::*;
use chat_orders::world::{NAMES, When};
use chat_orders::{Broken, Run, Scenario, check};

const SARO: usize = 0;
const RAYA: usize = 1;
const PAX: usize = 2;
const MIRA: usize = 3;

fn judge(run: &Run) -> Vec<Broken> {
    let world = &run.world;
    let mut broken = vec![];
    let members: BTreeSet<usize> = (0..NAMES.len()).filter(|&w| world.in_chat(w)).collect();
    // What is written in a split chat is lost to the other side, and the docs say so.
    for sent in world.sent.iter().filter(|s| s.when != When::ToNotice) {
        let shows = |w: usize| {
            world.shown[w]
                .iter()
                .filter(|s| s.text == sent.text)
                .count()
        };
        let (by, text) = (NAMES[sent.by], &sent.text);
        let others = || (0..NAMES.len()).filter(|&w| w != sent.by);
        // That the author's other device has it says nothing of anybody else.
        let mut peers = others().filter(|&w| world.account(w) != world.account(sent.by));
        if world.said_delivered(sent) && peers.all(|w| shows(w) == 0) {
            broken.push((
                "delivered-to-nobody",
                format!("{by}'s app says \"Delivered\" of \"{text}\", but nobody sees it."),
            ));
        }
        for w in others().filter(|w| sent.listed.contains(w)) {
            if shows(w) > 1 {
                broken.push((
                    "shown-twice",
                    format!("{} sees \"{text}\" twice.", NAMES[w]),
                ));
            }
            // A message must not need later ones to get through.
            let calm = if sent.when == When::Last {
                world.shown[w].len()
            } else {
                run.calm[w]
            };
            let arrived = world.shown[w][..calm].iter().any(|s| s.text == sent.text);
            if arrived || !members.contains(&w) || !members.contains(&sent.by) {
                continue;
            }
            let side = if world.needs_repair(sent.by) || world.needs_repair(w) {
                " One of them is told that the chat needs repair, which didn't help."
            } else {
                ""
            };
            let says = if world.said_delivered(sent) {
                "says \"Delivered\""
            } else {
                "gives no error"
            };
            broken.push((
                if sent.when == When::Last {
                    "chat-stays-broken"
                } else if world.was_ahead_of(w, sent) {
                    "overtaken-by-a-change"
                } else {
                    "never-arrives"
                },
                format!(
                    "{} doesn't see \"{text}\". {by}'s app {says}.{side}",
                    NAMES[w]
                ),
            ));
        }
    }
    for (w, screen) in world.shown.iter().enumerate() {
        for author in 0..NAMES.len() {
            let place = |text: &str| world.sent.iter().position(|s| s.text == text);
            let places: Vec<_> = screen
                .iter()
                .filter(|s| s.author == Some(author))
                .map(|s| place(&s.text))
                .collect();
            if !places.is_sorted() {
                broken.push((
                    "out-of-order",
                    format!(
                        "{} sees {}'s messages out of order.",
                        NAMES[w], NAMES[author]
                    ),
                ));
            }
        }
    }
    for &(by, whom) in &run.added {
        if members.contains(&by) && !world.listed(by).contains(&whom) {
            broken.push((
                "invitation-dropped",
                format!(
                    "{} never gets in. {}'s app said that adding them worked.",
                    NAMES[whom], NAMES[by]
                ),
            ));
        }
    }
    for &w in &members {
        let listed = world.listed(w);
        if listed != members {
            let names = |who: &BTreeSet<usize>| {
                who.iter().map(|&w| NAMES[w]).collect::<Vec<_>>().join(", ")
            };
            broken.push((
                "wrong-member-list",
                format!(
                    "{} sees the members {}, but the chat is open for {}.",
                    NAMES[w],
                    names(&listed),
                    names(&members)
                ),
            ));
        }
    }
    broken.sort();
    broken
}

fn main() {
    let group = |name, members, lists| Scenario {
        name,
        direct: false,
        members,
        meddling: false,
        store: true,
        new_device: None,
        lists,
    };
    let scenarios = [
        group(
            "lossy-network",
            3,
            vec![
                vec![Write(SARO), Write(SARO)],
                vec![Write(RAYA), Hear(RAYA)],
                vec![Lose(RAYA)],
                vec![Lose(PAX)],
            ],
        ),
        // Mira is another device of Saro's, who made the group.
        Scenario {
            new_device: Some((MIRA, SARO)),
            ..group(
                "new-device",
                3,
                vec![
                    vec![Endorse(MIRA), Wait(SARO), Write(SARO), Wait(SARO)],
                    vec![Write(RAYA), Hear(RAYA), Wait(RAYA)],
                    vec![Hear(MIRA), Write(MIRA)],
                ],
            )
        },
        Scenario {
            store: false,
            new_device: None,
            ..group(
                "lossy-network-without-a-store",
                3,
                vec![
                    vec![Write(SARO), Write(SARO)],
                    vec![Write(RAYA), Hear(RAYA)],
                    vec![Lose(RAYA)],
                    vec![Lose(PAX)],
                ],
            )
        },
        group(
            "write-while-somebody-joins",
            3,
            vec![
                vec![Add(SARO, MIRA), Wait(SARO), Hear(SARO)],
                vec![Hear(RAYA), Wait(RAYA)],
                vec![Write(RAYA)],
                vec![Hear(PAX)],
            ],
        ),
        group(
            "two-add-the-same-person",
            3,
            vec![
                vec![Add(SARO, MIRA), Hear(SARO), Wait(SARO)],
                vec![Add(RAYA, MIRA), Hear(RAYA), Wait(RAYA)],
                vec![Write(PAX)],
            ],
        ),
        group(
            "two-add-different-people",
            2,
            vec![
                vec![Add(SARO, PAX), Hear(SARO), Wait(SARO)],
                vec![Add(RAYA, MIRA), Hear(RAYA), Wait(RAYA)],
            ],
        ),
        group(
            "invitation-lost",
            3,
            vec![vec![Add(SARO, MIRA), Wait(SARO)], vec![Lose(MIRA)]],
        ),
        Scenario {
            name: "direct",
            direct: true,
            members: 2,
            meddling: false,
            store: true,
            new_device: None,
            lists: vec![
                vec![Write(SARO), Write(SARO)],
                vec![Write(RAYA), Hear(RAYA)],
                vec![Hear(SARO)],
            ],
        },
        Scenario {
            name: "direct-on-a-lossy-network",
            direct: true,
            members: 2,
            meddling: false,
            store: true,
            new_device: None,
            lists: vec![vec![Write(SARO), Write(SARO)], vec![Lose(RAYA)]],
        },
    ];
    std::process::exit(check(
        &scenarios,
        judge,
        include_str!("../../../skills/verify-chat-delivery/findings.txt"),
    ));
}
