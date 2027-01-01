---
name: verify-chat-privacy
description: "Check that only the people on the member list can read a chat, in every order of events. Use when changing who is in a conversation or who can read it: adding, removing or re-adding members, commits and when they are finalized, MLS, reliability keys, Welcomes, key packages, signers and their auth (core/conversations/src/conversation, core.rs, identity.rs, inbox_v2.rs)."
---

# Verify who can read a chat

**The rule:** nobody reads a message who isn't on the member list that its author sees, and somebody removed is out.
**The harm:** otherwise people write to somebody they believe gone, or never knew was there.

Also checked: every message shows its real author, nobody sees a message that no one wrote, and neither the text nor the group's name crosses the network unencrypted.

The check runs the real code. Four real clients (`libchat::Core`) share a network and clocks that the check controls, and it takes them through **every order** of a scenario's steps. There is no model that could differ from the code.

## Does a change touch this?

It does if it changes one of these.

| Code | What it does for the rule |
|---|---|
| `group_v3/state/defaults.rs`, `group_v3.rs`: `stage_add`, `new_from_welcome`, `held_group_to_replace` | Add, remove, join |
| `group_v3/commits.rs`, `finality.rs`, `debug_data.rs`: `reported` | Which of several changes wins, and when. The losers are dropped |
| `group_v3/handlers.rs`, `group_v1.rs`: `handle_payload` | Decrypting, and who the author is |
| `group_v3/sds_fs.rs`, `sds_channel.rs` | Encrypting headers |
| `group_v3/readd.rs`, `sealed.rs`, `beacons.rs` | Taking a member back in |
| `core.rs`: `group_signers`; `identity.rs`: `require_valid`; `mls_utils.rs`: `validate_keypackage` | The member list, and who may be on it |
| `inbox_v2.rs` | Invitations |

Sync commit: `e6415b76dfb3ce9706bfd2ae603eb75cb111ae20`

Covered: `core/conversations/src/conversation`
Covered: `core/conversations/src/core.rs`
Covered: `core/conversations/src/identity.rs`
Covered: `core/conversations/src/inbox_v2.rs`
Covered: `core/conversations/src/inbox_v2`

## Run it

```sh
.claude/skills/verify-chat-privacy/check.sh                            # about 25 seconds on 4 cores
.claude/skills/verify-chat-privacy/check.sh remove-while-another-adds  # one scenario, with the steps of its known findings
.claude/skills/verify-chat-privacy/check.sh self-test                  # about a minute, after changing the check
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
- **Is the rule right?** `judge` in `.claude/verification/src/bin/privacy.rs` is the rule. If a change is meant to alter who may read, change it there, and tell the user.

To look closer, write the steps as a test with `TestHarness`. Start from `groupv3_removed_member` in `core/integration_tests_core/tests/test_group_v3.rs`.

Report a bug to the user with its steps. Don't add it to `findings.txt` or weaken the rule to get a pass.

## When the code changed

The check always runs the code as it is, so its result holds for the change. What can fall behind are the scenarios.

1. Look at what changed: `git diff <sync commit> -- <covered path>`.
2. If a change brings a new way into a chat or out of it, or a new thing that a member can do to others, add a `Step` in `.claude/verification/src/lib.rs`, and a scenario in `src/bin/privacy.rs`. Keep a scenario under about 2,000 orders.
3. If `COMMIT_FINALIZE_TIMEOUT` changed, change `PAST_THE_COMMIT_TIMEOUT` too.
4. Run `self-test`. If a mistake's place in the code is gone, correct it in `faults.tsv`.
5. Then set "Sync commit" to the commit you looked at.

## Known findings

Both happen in the code at the sync commit, and are not fixed.

1. **A removal can be undone without a word** (`removal-undone`). Saro removes Pax. Within the next two minutes somebody else makes a change too, such as adding Mira. Only one of the two takes effect, the one with the lower fingerprint, and `drop_expired_deferred_commits` drops the other. If that is the removal, Pax stays and reads on. Saro's call had returned `Ok`, and no event says that it came to nothing. Pax gets the removal two minutes before it takes effect, and can answer it with a change of their own. The check shows that this works by luck. A modified client could probably make it work every time, by trying changes until one has a low fingerprint; that is reasoning, not tested.
2. **A revoked device reads on, and the list no longer shows it** (`read-by-unlisted`). `group_signers` leaves out members that fail auth, but nothing removes them from the group. So after somebody revokes a stolen laptop, it vanishes from the others' member lists and still decrypts all they write.

### When a finding is fixed

Take its lines out of `findings.txt` and out of this list. From then on the check fails if it comes back.

## What it covers

Every order of the steps in these scenarios, in groups of three (GroupV3) that a fourth may join, and in direct chats of two (DirectV1):

| Scenario | |
|---|---|
| `remove` | One is removed, and asks to be taken back. The others write |
| `add` | One joins and must not read what was written before |
| `remove-while-another-adds`, `removed-one-answers-with-a-change` | Two changes at once |
| `revoke` | A device is revoked |
| `meddling-network`, `direct` | The network garbles and repeats every payload |

After its steps, everyone is online until all is calm, and writes again. Which of two changes at once wins is chance, so those orders run several times. `check.sh self-test` makes the mistakes in `faults.tsv` in a copy of the code and expects each to be caught.

It takes for granted:

- MLS and the ciphers (openmls, libcrux, chacha20poly1305) are sound.
- "Receives" takes in everything that waits, in the order it was sent.

It leaves out:

- Members with modified apps, apart from what the API lets them do. So it says nothing about forged headers, beacons or re-add requests; for those there are the unit tests in `sealed.rs`, `external.rs` and `readd.rs`.
- What the network learns from addresses, sizes and times.
- What headers show to a member after they were removed: up to four more epochs, by design (`sds_fs.rs`).
- The two minutes until a removal takes effect. The removed member reads on during them, and is still on the list.
- GroupV2, DirectV2, and what is stored on the device.
