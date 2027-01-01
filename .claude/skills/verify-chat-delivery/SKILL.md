---
name: verify-chat-delivery
description: "Check that every message reaches everybody in the chat, once and in order, and that \"Delivered\" is true, in every order of events. Use when changing how messages are sent, resent, fetched, buffered, ordered or acknowledged, or how members join and changes take effect (core/conversations/src/conversation, core.rs, the sds dependency)."
---

# Verify that messages arrive

**The rule:** everybody on the member list that an author sees gets the message, once and in order.
**The harm:** otherwise people miss messages, and the author believes that they read them.

Also checked: "Delivered" is said only if somebody sees the message, an addition that the app accepted happens, everyone ends with the same member list, and a chat that broke works again after repair.

The check runs the real code. Four real clients (`libchat::Core`) share a network and clocks that the check controls, and it takes them through **every order** of a scenario's steps. There is no model that could differ from the code.

## Does a change touch this?

It does if it changes one of these.

| Code | What it does for the rule |
|---|---|
| `group_v3/sds_channel.rs`, and the `sds` version in `core/conversations/Cargo.toml` | Resends, fetches what is missing, puts in order, says "Delivered" |
| `group_v3/handlers.rs`: `handle_mls_protocol_msg`, `handle_later_epoch_msgs` | What becomes of a message from before or after a change of members |
| `group_v3/commits.rs`, `finality.rs` | When a change takes effect, and which of several wins |
| `group_v3.rs`: `wakeup`, `stage_add`; `group_v3/send.rs`; `inbox_v2.rs` | The timer, and invitations |
| `group_v3/sync_state.rs`, `state/`, `readd.rs`, `beacons.rs` | Noticing a split and repairing it |
| `group_v1.rs`, `causal_history.rs` | Direct chats |

Sync commit: `e6415b76dfb3ce9706bfd2ae603eb75cb111ae20`

Covered: `core/conversations/src/conversation`
Covered: `core/conversations/src/core.rs`
Covered: `core/conversations/src/causal_history.rs`
Covered: `core/conversations/src/inbox_v2.rs`
Covered: `core/conversations/Cargo.toml`

## Run it

```sh
.claude/skills/verify-chat-delivery/check.sh                             # about 15 seconds on 4 cores
.claude/skills/verify-chat-delivery/check.sh write-while-somebody-joins  # one scenario, with the steps of its known findings
.claude/skills/verify-chat-delivery/check.sh self-test                   # about a minute, after changing the check
```

The first run also compiles the dependencies, which takes about 3 minutes. It needs Cargo, and `protoc` or Nix.

| Exit | Meaning | What to do |
|---|---|---|
| 0 | The rules hold, apart from the known findings | If it also says `CHANGED`, go on with "When the code changed" |
| 1 | `BROKEN`: a rule is broken in a new way | "Is it a real bug?" |
| 2 | The check itself failed, or no longer catches mistakes | Repair it |
| 3 | `GONE`: a known finding no longer happens | "When a finding is fixed" |

## Is it a real bug?

The printed steps did happen in the real code, in that order. So ask only whether they can happen to people:

- **Can the steps come in this order?** "Two minutes pass" for one member and not for another means that messages were late, or that a device slept or was offline. That is normal.
- **Is the rule right?** `judge` in `.claude/verification/src/bin/delivery.rs` is the rule. If a change is meant to alter what people are promised, change it there, and tell the user.

To look closer, write the steps as a test with `TestHarness`. Start from `groupv3_resend_heals_a_lost_message` in `core/integration_tests_core/tests/test_group_v3.rs`.

Report a bug to the user with its steps. Don't add it to `findings.txt` or weaken the rule to get a pass.

## When the code changed

The check always runs the code as it is, so its result holds for the change. What can fall behind are the scenarios.

1. Look at what changed: `git diff <sync commit> -- <covered path>`.
2. If a change brings a new way to send, lose or hold back messages, add a `Step` in `.claude/verification/src/lib.rs`, and a scenario in `src/bin/delivery.rs`. Keep a scenario under about 2,000 orders.
3. If `COMMIT_FINALIZE_TIMEOUT` changed, change `PAST_THE_COMMIT_TIMEOUT` too. If retries now take longer than 16 minutes, so must `calm_down`.
4. Run `self-test`. If a mistake's place in the code is gone, correct it in `faults.tsv`.
5. Then set "Sync commit" to the commit you looked at.

## Known findings

All happen in the code at the sync commit, and are not fixed.

1. **A message written while the members change gets lost, and says "Delivered"** (`overtaken-by-a-change`, `delivered-to-nobody`). Saro adds Mira. Two minutes later the change takes effect, first for Saro and a moment later for Raya. What Raya writes in between is from the old epoch, and `handle_mls_protocol_msg` drops it on Saro's side ("dropping message from past epoch"). SDS has acknowledged it by then, so Raya sees "Delivered" and nothing sends it again. One second of delay is enough, and the gap is as long as somebody's device was offline.
2. **A group can split for good** (`chat-stays-broken`, `wrong-member-list`). Two members each add somebody, and one of the two hears of the other's change only after it took effect. Each side goes on with its own change. Two requests for repair did not mend it. In a split of two against two, the members in the example are not even told.
3. **An addition can come to nothing without a word** (`invitation-dropped`). If two members add somebody at once, one addition is dropped (`drop_expired_deferred_commits`). The call had returned `Ok`. This is the cause of finding 1 of `verify-chat-privacy` too.
4. **A lost invitation is never sent again** (`wrong-member-list`). Everyone sees Mira on the member list, but Mira has no chat.
5. **In a direct chat, a lost message stays lost** (`never-arrives`). DirectV1 sends once. The author gets no error, and no "Delivered" either.

### When a finding is fixed

Take its lines out of `findings.txt` and out of this list. From then on the check fails if it comes back.

## What it covers

Every order of the steps in these scenarios, in groups of two or three (GroupV3) that others may join, and in direct chats of two (DirectV1):

| Scenario | |
|---|---|
| `lossy-network`, `lossy-network-without-a-store` | Messages get lost, and can be fetched from a store or not |
| `write-while-somebody-joins` | |
| `two-add-the-same-person`, `two-add-different-people` | Two changes at once |
| `invitation-lost` | |
| `direct`, `direct-on-a-lossy-network` | |

After its steps, everyone is online until all is calm. Who is told that the chat needs repair asks for it, twice if need be. Then everyone writes once more, and that must arrive. Which of two changes at once wins is chance, so those orders run several times. `check.sh self-test` makes the mistakes in `faults.tsv` in a copy of the code and expects each to be caught.

It takes for granted:

- The network is healthy again in the end. Lost means lost: the delivery node's own backfill after a short absence is not counted on.
- "Receives" takes in everything that waits, in the order it was sent.

It leaves out:

- Restarts. Chats live in memory, so a restart ends them.
- What lies above `Core`: the `ChatClient` thread, chat_module, and the apps.
- Full buffers (500 messages) and more than one person's worth of messages at a time.
- Repair by asking another member (`group_retry_readd`), GroupV2 and DirectV2.
