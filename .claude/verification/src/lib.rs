//! Takes real chat clients through every order of a scenario's steps, and collects the orders that
//! break a rule.

pub mod world;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use world::{NAMES, When, Who, World};

/// `COMMIT_FINALIZE_TIMEOUT` in group_v3.rs, and one second.
const PAST_THE_COMMIT_TIMEOUT: Duration = Duration::from_secs(121);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Write(Who),
    Add(Who, Who),
    Remove(Who, Who),
    Leave(Who),
    Revoke(Who),
    /// The account this device belongs to starts to use it. See [`Scenario::new_device`].
    Endorse(Who),
    /// Asks to be taken back in.
    Repair(Who),
    /// Receives everything that waits.
    Hear(Who),
    /// Everything that waits gets lost.
    Lose(Who),
    /// Two minutes pass for this member, so a change they hold takes effect.
    Wait(Who),
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = |w: &Who| NAMES[*w];
        match self {
            Step::Write(w) => write!(f, "{} writes a message.", n(w)),
            Step::Add(by, w) => write!(f, "{} adds {}.", n(by), n(w)),
            Step::Remove(by, w) => write!(f, "{} removes {}.", n(by), n(w)),
            Step::Leave(w) => write!(f, "{} leaves.", n(w)),
            Step::Revoke(w) => write!(f, "{}'s account revokes this device.", n(w)),
            Step::Endorse(w) => write!(f, "{}'s account starts to use that device.", n(w)),
            Step::Repair(w) => write!(f, "{}'s app asks the group to take them back in.", n(w)),
            Step::Hear(w) => write!(f, "{} receives what was sent so far.", n(w)),
            Step::Lose(w) => write!(f, "What was sent to {} so far gets lost.", n(w)),
            Step::Wait(w) => write!(
                f,
                "Two minutes pass for {}, and their app's timer fires.",
                n(w)
            ),
        }
    }
}

pub struct Scenario {
    pub name: &'static str,
    /// A chat between two (DirectV1) and not a group (GroupV3).
    pub direct: bool,
    /// How many are in the chat from the start.
    pub members: usize,
    /// The network hands each member every payload garbled, then as it was, then again.
    pub meddling: bool,
    /// Members can fetch what they missed from the network's store.
    pub store: bool,
    /// The first is another device of the second's account, which doesn't know it yet.
    pub new_device: Option<(Who, Who)>,
    /// Each list keeps its order. Every way to interleave the lists is tried.
    pub lists: Vec<Vec<Step>>,
}

/// What an order led to.
pub struct Run {
    pub world: World,
    /// How many messages each member's screen showed once all was calm, before anyone wrote again.
    pub calm: Vec<usize>,
    /// The steps that the app took. It refuses some.
    pub taken: Vec<Step>,
    /// Who added and who removed whom, where the app said that it worked.
    pub added: Vec<(Who, Who)>,
    pub removed: Vec<(Who, Who)>,
}

fn everyone_writes(world: &mut World, when: When) {
    for who in 0..NAMES.len() {
        if world.in_chat(who) {
            world.write(who, when);
        }
    }
    world.calm_down();
}

fn run(scenario: &Scenario, order: &[Step]) -> Run {
    let mut world = World::new(scenario);
    let mut taken = vec![];
    let (mut added, mut removed) = (vec![], vec![]);
    for &step in order {
        let ok = match step {
            Step::Write(w) => world.write(w, When::Scenario),
            Step::Add(by, w) => {
                let ok = world.add(by, w);
                ok.then(|| added.push((by, w)));
                ok
            }
            Step::Repair(w) => world.repair(w),
            Step::Remove(by, w) => {
                let ok = world.remove(by, w);
                ok.then(|| removed.push((by, w)));
                ok
            }
            Step::Leave(w) => world.leave(w),
            Step::Revoke(w) => {
                world.revoke(w);
                true
            }
            Step::Endorse(w) => {
                world.endorse(w);
                true
            }
            Step::Hear(w) => {
                world.hear(w);
                true
            }
            Step::Lose(w) => {
                world.lose(w);
                true
            }
            Step::Wait(w) => {
                world.wait(w, PAST_THE_COMMIT_TIMEOUT);
                true
            }
        };
        if ok {
            taken.push(step);
        }
    }
    world.calm_down();
    let calm = world.shown.iter().map(Vec::len).collect();
    // Whose app then says that the chat needs repair asks for it, and asks again if need be.
    for _ in 0..2 {
        everyone_writes(&mut world, When::ToNotice);
        let ask: Vec<Who> = (0..NAMES.len())
            .filter(|&w| world.needs_repair(w))
            .collect();
        if ask.is_empty() {
            break;
        }
        for who in ask {
            world.repair(who);
        }
        world.calm_down();
    }
    everyone_writes(&mut world, When::Last);
    Run {
        world,
        calm,
        taken,
        added,
        removed,
    }
}

fn orders(lists: &[Vec<Step>]) -> Vec<Vec<Step>> {
    fn go(
        lists: &[Vec<Step>],
        at: &mut Vec<usize>,
        order: &mut Vec<Step>,
        all: &mut Vec<Vec<Step>>,
    ) {
        let mut done = true;
        for l in 0..lists.len() {
            if let Some(&step) = lists[l].get(at[l]) {
                done = false;
                at[l] += 1;
                order.push(step);
                go(lists, at, order, all);
                order.pop();
                at[l] -= 1;
            }
        }
        if done {
            all.push(order.clone());
        }
    }
    let mut all = vec![];
    go(lists, &mut vec![0; lists.len()], &mut vec![], &mut all);
    all
}

/// Which of two changes made at once wins is up to chance, in the code as well. Scenarios with few
/// orders are repeated until each outcome has come up.
const RUNS: usize = 200;

/// A broken rule: its short name, and what happened, in words.
pub type Broken = (&'static str, String);

struct Example {
    times: usize,
    steps: Vec<Step>,
    what: String,
}

/// Runs all orders of all scenarios, and compares what broke with the known findings: lines of
/// scenario, rule and number of the finding. Returns the exit status.
pub fn check(scenarios: &[Scenario], judge: fn(&Run) -> Vec<Broken>, known: &str) -> i32 {
    let known: BTreeMap<(&str, &str), &str> = known
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut c = l.split_whitespace();
            let mut next = || c.next().expect("scenario, rule, finding");
            ((next(), next()), next())
        })
        .collect();
    let only = std::env::args().nth(1);
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get());
    let (mut new, mut gone) = (false, false);
    for scenario in scenarios
        .iter()
        .filter(|s| only.as_deref().is_none_or(|o| o == s.name))
    {
        let orders = orders(&scenario.lists);
        let times = RUNS.div_ceil(orders.len());
        let next = AtomicUsize::new(0);
        let found: Mutex<BTreeMap<&str, Example>> = Mutex::default();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let n = next.fetch_add(1, Ordering::Relaxed);
                        if n >= orders.len() * times {
                            break;
                        }
                        let order = &orders[n % orders.len()];
                        let run = run(scenario, order);
                        let mut broken = judge(&run);
                        broken.dedup_by_key(|(rule, _)| *rule);
                        let mut found = found.lock().unwrap();
                        for (rule, what) in broken {
                            let steps = run.taken.clone();
                            match found.get_mut(rule) {
                                None => drop(found.insert(
                                    rule,
                                    Example {
                                        times: 1,
                                        steps,
                                        what,
                                    },
                                )),
                                Some(e) => {
                                    e.times += 1;
                                    if steps.len() < e.steps.len() {
                                        (e.steps, e.what) = (steps, what);
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
        let found = found.into_inner().unwrap();
        println!(
            "{}: {} orders, {} runs",
            scenario.name,
            orders.len(),
            orders.len() * times
        );
        if found.is_empty() {
            println!("  HOLDS in all of them");
        }
        for (rule, e) in &found {
            let number = known.get(&(scenario.name, *rule));
            match number {
                Some(n) => println!(
                    "  KNOWN FINDING {n}, still there: {rule}, in {} runs",
                    e.times
                ),
                None => println!("  BROKEN: {rule}, in {} runs", e.times),
            }
            new |= number.is_none();
            if number.is_none() || only.is_some() {
                for (i, step) in e.steps.iter().enumerate() {
                    println!("    {}. {step}", i + 1);
                }
                println!("    Then all is calm. {}", e.what);
            }
        }
        for ((_, rule), n) in known.iter().filter(|((s, _), _)| *s == scenario.name) {
            if !found.contains_key(rule) {
                gone = true;
                println!("  GONE: {rule}, finding {n}");
            }
        }
    }
    match (new, gone) {
        (true, _) => 1,
        (_, true) => 3,
        _ => 0,
    }
}
