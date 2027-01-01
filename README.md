> [!IMPORTANT]
> **This is marclawclaw's fork (φ) of [logos-messaging/logos-chat](https://github.com/logos-messaging/logos-chat),**
> not the Logos original, and not reviewed or endorsed by Logos. φ Chat Module
> ([marclawclaw/logos-chat-module](https://github.com/marclawclaw/logos-chat-module)) is built on it, in part: its
> `Cargo.toml` says which crates come from here. See
> [what differs](#what-differs-from-the-original).

# logos-chat

[![CI](https://github.com/logos-messaging/logos-chat/actions/workflows/ci.yml/badge.svg)](https://github.com/logos-messaging/logos-chat/actions/workflows/ci.yml)
[![Cargo Deny](https://github.com/logos-messaging/logos-chat/actions/workflows/cargo-deny.yml/badge.svg)](https://github.com/logos-messaging/logos-chat/actions/workflows/cargo-deny.yml)
![ProjectStatus]( https://img.shields.io/badge/Project_Status-Preview-orange)

λChat is an authenticated communication protocol for chat-like use-cases - with a focus on privacy and censorship-resistance.

Applications can connect and converse in a handful of calls: open a client,
start a group, send, and read the events that come back.

> **Status: pre-1.0, and moving.** Every crate is `0.1.0`, the protocol is not
> frozen. This project is under active development, and some breaking changes are expected.

---

## Building

Most of the workspace is plain Cargo:

```sh
cargo build          # default members: core + generic client
cargo test
```

`logos-chat` and `chat-cli` link the native `liblogosdelivery`, so they sit
outside the default members. The Nix dev shell builds it and exports
`LOGOS_DELIVERY_LIB_DIR`:

```sh
nix develop
cargo build -p logos-chat
```

## Testing

```sh
nix develop    # the workspace-wide recipes link the native library
just check     # tests + clippy across the workspace, warnings denied
just test
just clippy
```

## Use it as a library

There are two entry points, and which one you want depends on how much you want
to decide.

### `logos-chat` — the opinionated stack

One call commits to the whole Logos service stack: an embedded logos-delivery
node as the transport, the Logos keypackage + account registry, an installation
identity, and SQLCipher-encrypted storage on disk. Independently built clients
that call `open` are interoperable by construction.

```rust
use logos_chat::{DbKey, GroupMetadata, LogosConfig, open};

// The 32 bytes the database is encrypted with. Deriving them from a passphrase, or reading
// them out of the OS keychain, is the application's — the library runs no derivation.
let config = LogosConfig::new("/path/to/chat.db", DbKey::from(db_key_bytes));
let (mut client, events) = open(config)?;

println!("my address: {}", client.addr());

// A group, and someone to put in it.
let convo = client.create_group_conversation(
    &[&peer_account],
    GroupMetadata::new("weekend", "trip planning"),
)?;
client.send_message(&convo, b"who's driving?")?;
```

`LogosConfig` requires only a database path and key; the registry endpoint, the
embedded node's p2p settings and group timing all default.

### `logos-generic-chat` — bring your own everything

The same `ChatClient`, with the transport, registry and store as type
parameters. Nothing about Logos is baked in; implement `Transport` over your own
network and the client works unchanged.

```rust
use logos_generic_chat::{ChatClientBuilder, PendingInstallation, StorageConfig};

let pending = PendingInstallation::generate();
// ... the account endorses `pending.endorsement_request()` ...
let installation = pending.complete(account_addr);

// `build` fails unless `my_auth` confirms the endorsement.
let (mut client, events) = ChatClientBuilder::new(installation)
    .transport(my_transport)      // any `Transport` impl
    .registration(my_registry)    // any `RegistrationService`
    .auth(my_auth)                // any `AuthService`
    .storage_config(StorageConfig::Encrypted { path, key })
    .build()?;
```


## Architecture

Three layers, calls flowing down, events flowing up:

```mermaid
flowchart TB
    A["Application:<br>message handling, UI/UX"]
    B["Client:<br>threading, networking"]
    C["Core:<br>strictly synchronous, no threads, no callbacks"]

    A -- "method calls" --> B
    B -- "method calls" --> C
    C -.->|"PayloadOutcome (sync return)"| B
    B == "Event (async channel)" ==> A
```

The core mentions no threads and starts no work of its own; everything external
reaches it as an injected service.

## Repository map

```
account/       account identity, shared with the rest of Logos
  account-log/     append-only signed account log: entries, invariants, encoding
  account/         crate `account`: accounts and the resolver over published logs

core/          protocol and storage components. All code is synchronous.
  conversations/   crate `libchat`: the synchronous core, conversation types, causal history
  crypto/          key types, HKDF, XEdDSA
  storage/         store traits
  sqlite/          SQLCipher-backed store
  integration_tests_core/  multi-client test harness

crates/        the client layer
  generic-chat/    crate `logos-generic-chat`: ChatClient, builder, events — transport-agnostic
  logos-chat/      the opinionated Logos stack chat client.

extensions/    pluggable implementations
  components/          registries, delivery helpers, wakeup
  embedded-logos-delivery/  an embedded Waku node as a Transport
  message-store/       an application's chat messages in its own SQLite database

bin/chat-cli/  example terminal chat app
docs/adr/      architecture decision records
```


## What differs from the original

It speaks the same protocol as the original. A change that alters what goes over the network has to be listed here.

| Change | On the network |
|---|---|
| `message-types` encodes a body of any content type (`encode_content`), and keeps the body when it decodes a type it does not know | Same envelope as the original |
| `message-types` can give a message a timer (`encode_timed`), for disappearing messages. Removing the message is up to the application | One more field in the envelope, `timer`. The original skips it: it shows the message, and keeps it |
| Conversations are kept in the store and loaded when a client opens (upstream's draft #409), and a client reopens without its registry | Nothing |
| `create_direct_conversation_v2` makes a direct conversation that reports delivery. `create_direct_conversation` still makes the kind that every released version reads | Upstream's own DirectV2. No released version reads it, its development version does |
| Invitations, and everything in a direct conversation, are sent again until the other side shows that it has them. The sender waits longer each time, and gives up in the end | The same bytes again. Released versions ignore them, but 0.4.1 logs an error for each |
| A group message written just before a membership change is still read after it. Each client keeps the keys of the last 5 epochs for that | Nothing |
| A group message that waits for an earlier one nobody can supply is shown after 10 minutes, where it was thrown away | Nothing |
| A group that two membership changes split agrees on who has to come back, and they ask on their own after 10 minutes | Upstream's own request and beacon, sent more often |
| Removing or adding somebody in a GroupV3 group is done again until it takes effect. Of two changes made at once the group keeps one, and the other was lost without a word | Another commit. Which one wins is unchanged |
| Nothing is sent while a device that its account revoked is in the conversation (`RevokedMember`). A GroupV3 group removes the device by itself | An ordinary removal |
| The client says what became of each message it sent (`MessageSent`, `MessageFailed`), and sends one again (`resend_message`) | The same bytes a second time. The original drops the copy |
| A GroupV3 group can be renamed (`set_group_metadata`) | A commit that replaces the group's metadata extension. The original applies it and shows the new name |
| A GroupV3 group has admins (`set_member_role`) and a rule for who may invite (`set_invite_policy`). Whoever creates it is its admin, and everybody may invite until an admin says otherwise. A group of the original's has neither until somebody sets them, and everybody in it may do everything | More bytes after the description in the metadata extension. The original joins, reads the name and description, and skips the rest. It knows no roles, so its user can still remove, rename and invite |
| A member refuses a commit its author had no right to make, as long as everybody in the group runs this version. With the original in the group the roles are advice: every client here keeps to them, but follows what the original commits, because refusing would split the group. Only an admin can bring the original into a group with roles | Key packages and leaves list proposal type `0xFF03`. The original ignores it |
| A member who is no admin can still repair a forked one | In a group where everybody runs this version, the repair commit also carries the forked member's signed request, in a proposal of type `0xFF03`. The original never gets one |
| A member can leave a GroupV3 group for good (`leave_group`), with every installation of the account. Another member's client then removes them | A signed request in a frame under tag 8 of `GroupV3Frame`, then an ordinary removal. Where everybody runs this version the removal also carries the request, in a proposal of type `0xFF03`. The original ignores the request and applies the removal. With nobody but the original left in the group, it goes on listing who left |
| One account on several installations: a new conversation starts with the creator's other installations in it, and a GroupV3 or DirectV2 one adds an installation that a member's account endorses later. The member's own installations do it, then the others in turn. So somebody who lost their only computer is back in on the next one | An ordinary add. The original applies it. A direct conversation of the original's kind (DirectV1) gets no later additions |
| Any member adds another installation of an admin's, or of anyone where only admins invite, if the account itself endorses it. Otherwise a group would stay without its only admin once they lost their computer | In a group where everybody runs this version, the add also carries the account's signed log, as the registry serves it, in a proposal of type `0xFF03`. Key packages and leaves list proposal type `0xFF04` to say that they take it. With the original or an earlier version of this one in the group, an admin has to do it |
| An account's revoked installation keeps its seat for up to 10 minutes while another installation of the account is still to be added. Nothing is sent meanwhile | The same commits in another order |
| That the sender's own other installation has a message doesn't make it delivered | Nothing |
| A conversation this account left or was removed from reads `Closed`, also after a restart, and the client unsubscribes from it | Nothing |

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE),
at your option.
