# Accounts and shared state on Paseo RS

Paseo RS checks account grants on every host. The app still uses the connected-clients view until the security review clears `daemonAccounts`. See [permissions](permissions.md) for the shared authority model.

## What TS does

| Feature                       | Where TS keeps it                                                   | Per user? |
| ----------------------------- | ------------------------------------------------------------------- | --------- |
| Accounts and permissions      | `accounts` table in the access store                                | yes       |
| Prompt attribution            | `author: { accountId, label }` on `user_message` items              | yes       |
| Workspace pins                | `pinnedAt` on the workspace record, broadcast to every client       | no        |
| Providers, profiles, logins   | Daemon config and the host's provider homes                         | no        |
| Sidebar arrangement and order | App local storage                                                   | device    |
| Account `metadata`            | Plugin data; Paseo never reads a key; writing needs `access.manage` | yes       |

TS has no per-user preference store. Do not add one to RS in the name of parity.

## Phase 1: accounts without new authority

Phase 1 changes identity, not authority. Every existing token keeps full access. Ship it so Phase 2 starts from account ids already recorded everywhere.

### Account table

- Core migration step 2 adds `accounts (id TEXT PRIMARY KEY, label TEXT NOT NULL, service INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, revoked_at INTEGER)` and seeds `owner` (label `Owner`). The id `owner` matches the TS root account.
- The same step adds `tokens.account_id TEXT` and sets it to `owner` on every client token. Agent tokens keep it null: an agent's prompts are attributed through `origin.kind = "agent"`.
- New client tokens (pairing, LAN approval, CLI) are issued to `owner`.

### Cluster replication

- `ClientTokenRecord` gains `account_id: Option<String>`. A record without it imports as `owner`, so older peers keep working.
- Accounts do not replicate in Phase 1. Every host seeds the same `owner`.

### Callers and origin

- `Caller::Client` carries `account_id`. `auth.rs` reads it with the token.
- `MessageOrigin` gains optional `account_id`, set from the caller where the connection scopes its origin (`core/src/server.rs`). Forwards and the agent holder already carry the origin, so a forwarded prompt keeps the account of the person who sent it.
- The app's RS adapter maps `origin.account_id` to the TS-shaped `author` on `user_message` items. The timeline draws an author only when a thread has more than one, so a solo thread looks the same as before.

### Not in Phase 1

- No `access.*` RPCs, and `server_info.features.daemonAccounts` stays false. The app already shows the password and connected-clients view for hosts without it (`packages/app/src/devices/connected-devices-view.tsx`).
- No permission checks. Do not add partial ones: an unclassified RPC is an open door, so permissions land as one complete classification in Phase 2.

## Phase 2: permissions (when a second person needs access)

1. Classify every RPC with one permission from the [permissions table](permissions.md#permissions), enforced at the registry. Done; see [classification](#classification).
2. Routed calls run with the caller's grants, checked on the host that runs them. See [routed authority](#routed-authority). This replaces "a client token has full access on every host".
3. `access.*` RPCs and [invitations](#invitations).
4. Avatars last. Hub external accounts are [Phase 3](#phase-3-hub-external-accounts).

### Classification

- Every client or agent method and topic declares `MethodOpts::permission(Permission::…)`. `Ctx::call_local` and `Ctx::subscribe_local` check it before dispatch and answer `forbidden` with `data.permission` naming what is missing. `every_reachable_method_declares_a_permission` in `paseo-daemon` fails on an unclassified one. A method without a permission needs every permission, so only the owner can call it. `internal` methods take none.
- Classify a method by its TS equivalent in `packages/server/src/server/authorization/operation-permissions.ts`. Where TS accepts a list that includes `hub.execute`, RS takes the other permission. A topic takes its read method's permission.
- Core migration step 3 adds `accounts.permissions_json` (permission strings, never roles) and `accounts.metadata_json`, and grants the owner every permission. `Auth::account_permissions` reads an account's grants and caches them until an account changes. A revoked account's tokens stop verifying and its live connections are cut.
- Agent tokens hold `AGENT_PERMISSIONS`: `workspace.read`, `workspace.write`, `workspace.manage`, `automation.manage` and `daemon.read`, inside today's workspace scope. TS agents reach `daemon.read` through `list_hosts` and the provider tools. `agents_hold_every_permission_their_methods_need` keeps every agent method within that set.
- Peers and the daemon itself hold every permission: a cluster is one trust domain ([routed authority](#routed-authority)).
- Reading the host outside registered workspaces needs `workspace.write`, an intentional difference from TS, which allows it with `workspace.read`. This covers file operations by `cwd`, `agent.sessions.list`, `project.trust.status`, `fs.suggest` and `project.suggestions`. Otherwise a Viewer could read any file the daemon user can, such as SSH keys. Operators and owners already act as the host user through terminals. They can use an unregistered directory without opening a project, except its project configuration (`project.config.read` and `project.config.write`), which needs a workspace, as TS needs a known project. Agents and scoped sessions still need an accessible workspace.
- File methods guard the daemon's home and the TS daemon's `~/.paseo` by the [TS rule](../SECURITY.md#local-daemon-trust-boundary), inside workspaces too: owners use everything but secrets, everyone else only the user-content folders. The RS database and its copies count as secrets, because they hold the cluster link secret and the MCP signing key. `fs.suggest` still names folders there, which TS hides.
- The agent holder checks again with the daemon's accounts: it reads the grants from the daemon's `paseo.db` at every check, uncached, because account changes happen in the daemon (`holder_owner::use_host_accounts`, `auth::HostAccounts`). Its own store's `owner` is never consulted. Holder protocol 14 is the first whose holder declares a permission for every method and records the account that started each agent. A daemon attaches only to a holder of its own protocol, so the deploy that brings 14 replaces an older holder ([holder protocol bumps](rs-deploy.md#holder-protocol-bumps)) instead of letting its agents act for the owner.

RS-only methods, classified from the permissions table:

| Methods                                                                                                                               | Permission         | Why                                                                                                                                                                                                                                                                       |
| ------------------------------------------------------------------------------------------------------------------------------------- | ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cluster.create`, `invite`, `join`, `link`, `unlink`, `remove_host`, `leave`, `rename`                                                | `tunnel.manage`    | Connected-host management, as TS `hosts.add/update/remove`                                                                                                                                                                                                                |
| `cluster.get`, `host.list`, `hosts` topic, `host.info`, `host.ping`, `rpc.list`                                                       | `daemon.read`      | As TS `hosts.list` and `ping`                                                                                                                                                                                                                                             |
| `cluster.update`, `daemon.upgrade.start`, `daemon.holder.restart`, `daemon.update.apply`                                              | `daemon.manage`    | Restart or update the daemon                                                                                                                                                                                                                                              |
| `daemon.update.check`, `daemon.holder.status`                                                                                         | `daemon.read`      | Status only                                                                                                                                                                                                                                                               |
| `token.issue`, `token.list`, `token.revoke`, `token.web_code`                                                                         | `access.manage`    | Credentials, as TS pairing offer and clients list; `token.issue` issues to the caller's own account. A manager other than the owner lists and revokes only other accounts' client tokens, never the owner's, a `link:` token or an agent's, as `access.credential.revoke` |
| `access.status.get`, `access.accounts.list` and topic, `access.account.update`, `access.account.avatar.*`, `access.credential.revoke` | `daemon.read`      | TS accepts any non-Hub permission and checks the rest in the handler; a method here declares one permission, and both presets hold `daemon.read`. The handlers apply the TS rules: another account needs `access.manage`                                                  |
| `et.session.create`                                                                                                                   | `workspace.write`  | A shell, like a terminal                                                                                                                                                                                                                                                  |
| `project.trust`                                                                                                                       | `workspace.manage` | Lets project setup and scripts run; `project.trust.status` is `workspace.read`                                                                                                                                                                                            |
| `permission.grant.create`, `permission.grant.revoke`                                                                                  | `workspace.write`  | Agent control; `permission.grant.list` is `workspace.read`                                                                                                                                                                                                                |
| `jj.*`                                                                                                                                | `workspace.write`  | Version-control changes, as TS checkout operations; `jj.log`, `jj.diff`, `jj.status`, `jj.bookmarks`, `jj.op.log` and their topics are `workspace.read`                                                                                                                   |
| `thread.*`                                                                                                                            | `workspace.write`  | As TS `chat/*`; `thread.list`, `thread.get`, `thread.wait` and the topics are `workspace.read`                                                                                                                                                                            |
| `agent.btw.*`                                                                                                                         | `workspace.write`  | Prompts a fork; `agent.btw.list` and its topic are `workspace.read`                                                                                                                                                                                                       |
| `agent.tab.set`, `agent.hidden.set`                                                                                                   | `workspace.write`  | As TS `close_items`                                                                                                                                                                                                                                                       |
| `workspace.hidden.set`, `workspace.move`, `project.clone*` and the clone progress topic                                               | `workspace.manage` | Workspace and project lifecycle                                                                                                                                                                                                                                           |
| `workspace.open`                                                                                                                      | `workspace.read`   | Records the last open, as TS `client_heartbeat`                                                                                                                                                                                                                           |
| `notify.*`, `groq.key.*`, `speech.settings.*`, `daemon.mcp_injection.*`, idle cleanup settings                                        | `daemon.manage`    | Host configuration; their reads are `daemon.read`, except `notify.config.get` and `notify.subscribe_url`                                                                                                                                                                  |
| `notify.config.get`, `notify.subscribe_url`                                                                                           | `workspace.read`   | They return the ntfy topic, which reads and posts every notification; TS push registration takes `workspace.read`                                                                                                                                                         |

### Routed authority

Owner decisions (2026-12-21):

- A cluster is one trust domain. There are no per-host limits inside it, and the link authority between members is every permission. Connect a less-trusted machine as a TS-style connected host instead.
- Agents hold `workspace.read`, `workspace.write`, `workspace.manage`, `automation.manage` and `daemon.read` within their workspace scope (`AGENT_PERMISSIONS`).
- Agent tokens issued before Phase 2 have no account and act for `owner`.

Members hold every token hash and can propose tokens to the cluster record, so a per-member permission ceiling would limit nothing. The link authority of a live member is therefore every permission, and routed authority reduces to this rule: the host that runs a call intersects the grants the caller arrived with and its own copy of the caller's account.

**What travels.** `Caller::Client` and `Caller::Agent` carry `grants: Option<PermissionSet>`, and `Caller::Agent` carries `account_id`. `Auth::verify_id` fills `grants` with the account's permissions, within the agent preset for an agent. A token whose account has not arrived yet verifies with no grants. `cluster.forward` already carries the caller verbatim, so nothing else changes on the wire. Relay hops do not touch it, and `check_origin` keeps pinning agent and peer callers to their first hop.

**Who checks.** Only the host that runs the handler. `Cluster::admit` in the local branch of `forward_call` and `forward_sub` narrows the sent grants to `link_ceiling` and applies the older-peer rule; the agent callbacks in `cluster/src/dispatch.rs` end in the same branch. The registry then checks `permissions::effective_grants(sent, local account, ceiling)` for every client and agent caller, local or forwarded, so a downgrade applies to open sessions at their next call. The origin does not check: the method's classification belongs to the target's build, which can be newer. A missing or revoked account on the target yields no grants. `link_ceiling` is all permissions for a live member, and it stays as the seam for a future TS-style connected-host link that has a real ceiling.

**Replication.** Accounts replicate as `account/<id>` entries in the cluster record: label, service, permissions and `revoked_at`. A write carries a version one above the highest its host has seen, and the higher version wins, ties broken by origin, so a downgrade cannot lose to an earlier write from a clock that runs ahead (entries from before versions keep `(at, origin)` order, `COMPAT(account-version)`). Revocation is a tombstone, and `owner` stays seeded and never travels. A token imported before its account arrives has no authority until the account does. Revocation and downgrades reach a host with the flood (seconds), or within the 5-minute anti-entropy if the flood missed it. A partitioned host keeps the old grants until it reconnects, as it does for token revocation today. Because the target intersects with its own copy, a call from an origin whose copy is stale still gets the new grants once the target has them. When an account's grants change or it is revoked, locally or by an imported entry, each host cuts connections on that account's client and agent tokens, the holder's agent tokens included, and ends `cluster.forward` subscriptions carrying it (`Auth::account_changed`), so they reopen under the new grants. Calls already running finish. See [what a revoked account leaves running](#what-a-revoked-account-leaves-running) for processes. Every account is created through `Auth::create_account`, which announces it; the cluster replicates on that announcement. A change made while a member's report is still missing waits and is retried every 10 seconds.

**Agents.** Agent tokens never replicate. An agent reaches host B only as a forwarded `Caller::Agent` from its own host. Its token records the `account_id` of whoever started it (`agents.account_id`): the caller's account for `agent.create` and `agent.import`, which is the parent's for a child. Schedules and heartbeats record the account that created them (`schedules.account_id`). A run acts for that account with its current grants within the agent preset: it needs `workspace.write` to start or prompt an agent, a revoked account's runs fail, and a new agent's token records the account. A heartbeat prompts its existing agent, which keeps its account. Each run's prompt origin names the account. A schedule keeps its creator when it is updated, replaced or run by hand, so those calls need the caller to hold every grant the schedule's runs hold; TS records no creator. Schedules stored before this have no account and act for `owner` (`COMPAT(schedule-account)`). An agent's grants are the agent preset intersected with its account, and B applies the same intersection plus the existing workspace scope rule. Agent tokens issued before Phase 2, and agents a holder older than protocol 14 started, have a null account and resolve to `owner` locally, since every account was `owner` then (`COMPAT(agent-token-account)`).

#### What a revoked account leaves running

A cut connection ends what the account is doing over the wire, but some things it started run without one. Each records the account (`Caller::grant_account`) and registers with `Auth::on_account_changed`, which runs on every host after the cut. TS revokes only its network tunnels; RS also stops processes, because a shell or a turn keeps acting after its starter loses the right to start it.

| What it started                                 | Recorded in                                        | Stopped when the account lacks                                                                                                    |
| ----------------------------------------------- | -------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Terminals and scripts                           | `terminals.account_id` (terminals step 3)          | `workspace.write`: killed, kept in the list as after `terminal.kill`                                                              |
| ET sessions (`et.session.create`)               | The embedded ET server's session table             | `workspace.write`: unused credentials dropped, live streams ended                                                                 |
| Agent turns: its agents', and turns it prompted | `agents.account_id`, the running prompt's `origin` | `workspace.write`: cancelled through `agent.account.changed`, wherever the runtime runs; queued prompts stay held as after a Stop |
| The ntfy topic it read                          | Nothing: the topic is one per cluster              | `workspace.read`, when it held it before: the host where the change was made moves every reachable host to a new topic            |

A narrowing stops only what the new grants no longer allow. The ntfy topic moves through `notify.config.apply`, which also copies this host's on/off setting to the peers; the old topic gets one notice asking subscribers to subscribe again from the settings. A host that cannot be reached keeps the old topic.

**Older peers.** Older builds send no `grants`, and the Phase 1 `serde` default turns a missing `account_id` into `owner`, so an absent field must never mean authority. A target receives a caller without `grants` as `owner` only while its record has no account but `owner`, when no other authority can exist. Once it has another account, it refuses the call and names the host to update. Older builds cannot parse an `account` entry, so `Auth::create_account` refuses any new account while a live member has not reported the `cluster_accounts` capability in its link report (`Auth::check_new_account`), and `/cluster/accept` refuses a joiner that does not name it once the record holds accounts or their tokens, and a joiner that holds accounts while such a member is live. An older build also takes any client token for full access, so a non-owner token stays out of the record under the same rule, and no member sends an account or a live non-owner token to a peer that has not named `cluster_accounts` in its `cluster.sync` exchange or link report. That filter, not the join check, keeps them from an older member admitted in a race. A relay on an older build drops `grants`, so update every member.

**How TS differs.** A TS daemon admits each virtual session under the physical link's principal and intersects it with the `sessionPermissions` the origin sent at session open ([connected hosts](connected-hosts.md#ownership-and-authority)). B never sees A's accounts, so the link ceiling does the real work and A closes channels when grants change. RS clusters share accounts, check every call rather than every session, and have no meaningful link ceiling. Hosts that do not trust each other should connect as TS-style connected hosts, not join one cluster.

Implementation:

- [x] `effective_grants(sent, account, ceiling)` in `paseo_core::permissions`; grants are a `PermissionSet`.
- [x] `grants` on `Caller::Client` and `Caller::Agent`, filled by `auth.rs` at verify time. `account_id` on agent tokens and `Caller::Agent`.
- [x] Intersection in `forward_call`'s local branch, `forward_sub`, and the dispatch callbacks, with the legacy rule for a caller without `grants`.
- [x] `EntryValue::Account`, gated on `cluster_accounts`. Cut connections and forwarded subscriptions when an account entry changes.
- [x] Audit of handlers that fan out with `Caller::Internal`: every one calls an `internal` method (`workspace.move.receive`, `voice.*`, `dictation.transcribe`, `llm.generate`, `permission.grant.check`, `groq.key.own`) after the entry method checked the client against the same replicated account, so none forwards a client caller.
- [x] Schedules record their creator's account for the agents they start.

Tests: the routed-authority group at the end of `rust/crates/cluster/tests/cluster.rs` (in-process hosts with stand-ins classified as `workspace.list` and `agent.prompt`), `agent_on_another_host` in `rust/crates/daemon/tests/e2e.rs`, and unit tests in `permissions.rs` and `auth.rs`. They cover a viewer reading but not prompting on another host, forged grants, a downgrade made on C closing A's subscription on B, an operator-started agent denied after a downgrade, a revocation on A cutting a session and a forwarded subscription on B, and the older-peer and older-member rules.

### Invitations

An invitation is the only way to create an account or a credential that is not the owner's. It follows TS (`packages/server/src/server/access/`): a hashed, expiring, single-use token that carries its issuer's authority. A credential on RS stays a client token in the `tokens` table, not a device key.

Owner decisions (2026-12-21):

- LAN **Pair iPhone** defaults to Owner, a device on the owner account. Operator and Viewer create an account for another person, with the preset expanded into permissions.
- RS credentials stay bearer tokens. Credentials report `alg` `ed25519` with an empty `publicKeyB64`, and the app finds "this device" in the connected-clients list.
- The redeeming client chooses its token. The daemon accepts only the standard format, `psk_` and 48 lowercase hex digits (24 random bytes, what `token.issue` mints, `auth::is_standard_token`), and stores only its hash.
- Self-service `access.*` methods take `daemon.read`.

**Creating.** A caller with `access.manage` calls `access.invitation.create` for one of two targets:

- `new_account`: a label and explicit permissions. The app expands `ACCESS_PERMISSION_PRESETS` from `packages/protocol/src/access.ts`; the CLI and the Mac app expand operator (TS `collaborator`) and viewer (`daemon.read`, `workspace.read`) with `paseo_core::permissions::preset`. Store the expanded list, never the preset name.
- `existing_account`: another device for an account that already exists. Its permissions come from the account at use time.

The issuer can grant only permissions it holds, and only the owner can target the owner account. Redemption checks the issuer again, so an invitation dies when its issuer is revoked or narrowed. Defaults match TS: 24 hours, at most 30 days; the app asks for 10 minutes and the Mac's pairing window for two. Invitations live in core's `invitations` table (migration step 4, shaped like TS `pairing_invitations`), keyed by the SHA-256 of `paseo_inv_<secret>`. They stay on the host that issued them.

**Redeeming.** Every route ends in the same hello. The client generates its own token, presents it as its credential, and sends `hello { invite, token }` with the same token. The WebSocket upgrade admits an unknown token in the standard format and leaves the decision to the hello.

A direct link names an address, not a host, so an opened or scanned one could replace the login saved for a host without asking. A client with an `acceptServerId` callback therefore adds `identify: true` to its first hello. The daemon answers `identity { host }` and waits, under the same hello deadline, for the hello that redeems. The client compares the id with its saved hosts itself and never sends them. If the callback says no, the client hangs up with `DAEMON_IDENTITY_MISMATCH` and does not retry; the app then asks the user and dials again. The answer comes before any check of the token or invitation and is the same for all of them, so it can't be used to test either. It does give the host id to any peer that passes the origin check with a well-formed token, as TS `hello.challenge` does; the id grants nothing. A daemon from before `identify` redeems at once, so the client asks at the welcome instead and keeps the token in memory for the attempt after the user agrees. If the user declines there, the invitation is spent and its unused credential stays listed until someone revokes it.

In one transaction (`Auth::redeem_invitation`) the daemon checks the invitation is unconsumed, unexpired and still within its issuer's authority, sets `consumed_at`, creates the account for `new_account`, and inserts the token's hash with the target `account_id`. The connection then proceeds as that token. A retried hello whose token already verifies connects as it, so a welcome lost after redemption costs nothing. A failed redemption is an `unauthorized` error whose `data.reason` is the TS hello rejection reason (`invite_used` for one already redeemed or cancelled, `invalid_invite`, `invite_expired`, `account_revoked`, `invalid_credential` for a token already in use, or `update_required` when the cluster gate refuses a new account), then close 4003; the transaction rolls back and the invitation stays unconsumed. Redemption creates its account through the same `insert_account` and `account_created` steps as `Auth::create_account`.

| Route               | How the invite reaches the device                                                                                                                                                                                                                                                                                                                                                             |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| LAN approval on Mac | **Pair iPhone** asks Owner, Operator or Viewer, default Owner. Opening the window creates an invitation that expires with the window: `existing_account` `owner` for Owner, `new_account` for the others. After code approval the desktop redeems it with `paseo token redeem` (invitation in `PASEO_INVITE`), records the token digest in its device list, and sends the token to the phone. |
| QR or link (direct) | The app's **Pair or invite** form composes the TS direct link with `invite=`. The adapter chooses a token, redeems the invite on first connect, and exposes the token as `inviteToken`; the app saves it as the host's password in place of the invite.                                                                                                                                       |
| CLI                 | `paseo pair --invite owner\|operator\|viewer [--label]` prints the same link and QR. `paseo host add <link>` redeems it and saves the token in `remotes.json`, which `--url` then uses.                                                                                                                                                                                                       |
| Relay               | `relay.offer.create` puts a single-use `existing_account` invitation for the caller in the offer, so the device gets its own token. It keeps any LAN credential it has. `paseo relay pair` prints the same offer and asks before turning on a relay that is off (`--enable` skips the question).                                                                                              |

**Revoking.** All of these cut live sessions without waiting for a reconnect.

- `access.invitation.revoke` consumes a pending invitation.
- `access.credential.revoke` revokes one token. The existing token watch closes its connections with 4003. An account may revoke its own credentials without `access.manage`.
- `access.account.revoke` sets `revoked_at`, revokes every token of the account, and consumes the invitations it issued or targets. The owner cannot be revoked.
- `access.session.evict { accountId | sessionId }` closes connections with 4401 and revokes nothing, so the device can reconnect. `sessionId` is the connection id that the connected-clients list reports. Only the owner evicts the owner's sessions or a session without an account (a cluster peer link, an agent).
- `access.account.update` changes cut the account's open sessions, which reconnect under the new grants ([routed authority](#routed-authority)).

**Session scope.** Use `access.session.set_scope` with the session id from the welcome or connected-clients list. As for eviction, you need `access.manage` even for your own session. Only the owner may target an owner session or a connection without an account. A missing session returns `updated: false`.

A scope limits one connection. Omit a dimension to leave it unrestricted, or pass an empty array to match nothing. A workspace must match one entry in each supplied dimension (`projectIds`, `workspaceIds`, `pathPrefixes`). Each change must retain or narrow every existing restriction. You cannot clear a restriction with `null`. Reconnecting starts a new session under the account's grants.

RS checks targets on the receiving connection before calling the agent holder and filters directory results. A change invalidates open subscriptions and unspent download tokens issued on that connection. Cluster forwarding carries permissions only, so scoped connections cannot forward calls or subscriptions. Resource operations without a scope check are denied.

**Wire mapping.** RS uses the TS names without `.request` and the same payloads. The adapter maps the access SDK, including directory observation and session scope, to `DaemonClient`. It exposes avatar reads and writes through `access.accounts.getAvatar` and `setAvatar` as well as the client methods. Report the credential's `alg` as `ed25519` and `publicKeyB64` as an empty string: the app then names the current device through the connected-clients list. `access.status.get` reports the policy as `protected`. RS always requires a token. Avatars are files as in TS, and `avatarRevision` is derived from the image. `token.issue` and `token.web_code` issue to the caller's own account. Otherwise anyone with `access.manage` could mint owner tokens.

**Cluster.** Invitations stay on the issuing host. The account and token a redemption creates replicate under [routed authority](#routed-authority), which also refuses the first non-`owner` account while an older member is live. A redemption that would create it fails the same way, before `consumed_at` is set. An issuer revoked on another host kills its invitations once the account entry arrives, because redemption checks the issuer's local copy.

**Before advertising `daemonAccounts`:** item 1's complete classification and item 2's routed checks are enforced, every RPC above exists, and hello redemption works on the LAN, direct link and CLI routes.

#### Checklist and tests

- [x] Core migration: `invitations` table; hello `invite` and `token`; redemption in one transaction.
- [x] `access.*` account, credential, session and avatar handlers with the issuer-ceiling and owner rules; `access.accounts.changed` events (`paseo_core::access`).
- [x] `access.invitation.*` handlers.
- [x] `token.issue` and `token.web_code` issue to the caller's account.
- [x] Desktop **Pair iPhone** preset picker; `paseo pair --invite`; `host add` redeems.
- [x] Adapter maps `access.*` and saves the token in place of the invite.
- [ ] `daemonAccounts` advertised last, after the security review.
- [x] Test: a viewer invitation redeemed once fails a second redemption with `invite_used`, including two redemptions racing.
- [x] Test: an expired invitation fails with `invite_expired`. An invitation whose issuer was narrowed or revoked fails.
- [x] Test: an account with `access.manage` but not `daemon.manage` cannot invite with `daemon.manage`, and cannot target the owner.
- [x] Test: a malformed or already used client token is refused and leaves the invitation unconsumed; a retried hello with the same token connects.
- [x] Test: an `identify` hello names the host, leaves the invitation pending, and answers the same for an unknown invitation. The adapter leaves the invite unspent when `acceptServerId` says no.
- [x] Test: a revoked account's open session closes and its reconnect is refused. An evicted session can reconnect.
- [x] Test: a viewer's session gets `forbidden` on `agent.prompt`. After `access.account.update` narrows an operator, its session is cut and the reconnected one is refused.
- [x] Test: a redemption that would create the first non-`owner` account while an older member is live fails with `update_required` and leaves the invitation unconsumed.

## Phase 3: Hub external accounts

The Hub reaches RS as an account like any other ([permissions](permissions.md#hub)). The owner links it with `access.account.upsert_external { service: true }` and gives it a token through an `existing_account` invitation. Its grants decide what it may do: `hub.execute` runs agents, and `access.manage` lets it link and revoke accounts for its users. RS follows TS `upsertExternalAccount` and `setPolicy` (`packages/server/src/server/access/`), with the payloads field for field.

- `access.account.upsert_external` creates or updates the one account linked to `(provider, subject)`, in one transaction. The daemon never interprets either, so Hub user and role ids stay opaque. It needs `access.manage`, and the permissions it sets must be within the caller's, as for invitations. A repeat with the same subject (trimmed) updates the label, `service`, permissions and metadata in place. A change of permissions cuts the account's open sessions, as `access.account.update` does on RS; TS updates them live.
- Core migration step 5 adds `accounts.external_provider` and `external_subject` with a unique index. The link stays on the host that made it, like invitations and metadata; the account replicates. Link a user on the host the Hub enrolled with.
- A revoked account is refused (`failed_precondition`) unless `allowReactivate`. TS revives the same account. RS revocation is final (a cluster tombstone), so RS moves the identity to a new account that keeps the old metadata. The response carries the new id. The revoked account's tokens stay dead.
- Revoking the Hub's account revokes one principal, as in TS: its tokens close with 4003 and the invitations it issued die. The accounts it linked keep their own sessions until the Hub or a manager revokes them. TS also closes routed sessions opened through the Hub's link; RS has no such link.
- A `service` account is never a prompt author (TS `promptAuthor`): the origin of its prompts, and of a schedule it created, has no `account_id` (`Auth::prompt_author`). Authority still follows the account. The app leaves service accounts out of **Shared access** by the `service` flag.
- `access.policy.set` takes `access.manage`. RS always requires a token, as a TS daemon with `PASEO_PASSWORD` set does, and reports the relay latch on. So `mode: "open"` and `relayRequiresAuth: false` are `bad_request`, and any other change returns the unchanged policy with `enrolledCredentialId: null` and `disconnectedSessionCount: 0`.
- The adapter maps `setAccessPolicy` and `upsertExternalAccessAccount` to these methods, behind `daemonAccounts` like the rest of `access.*`.

- [x] `access.account.upsert_external` and `access.policy.set`, with the adapter mapping.
- [x] Tests in `rust/crates/core/tests/server.rs`: a Hub without `access.manage` cannot link; it cannot grant more than it holds; the upsert is idempotent on the subject, and reactivation is explicit; revoking the Hub cuts its sessions and invitations and leaves linked accounts; a service account is not a prompt author; `policy.set` needs `access.manage` and stays protected.
- [ ] `daemonAccounts` advertised after the security review (Phase 2 checklist).

## Favorites

Favorites follow TS pins: a flag on the workspace, shared by everyone on the host, synced to every device.

- The daemon stores `favorite` on the workspace (`workspace.update { id, favorite }`). A favorite workspace is never auto-archived.
- The sidebar stars projects. A project row is a favorite when any workspace in it, on any host, has `favorite` set. A row can merge the same repository across cluster hosts ([project identity](project-identity.md)), so the union is what every device sees.
- Starring a project sets `favorite` on its main checkout on each connected RS host that has the project, or on its newest live workspace when a host has no main checkout. Unstarring clears `favorite` on every workspace of the project on every connected host.
- A host that is offline during an unstar keeps its flag and brings the star back when it reconnects. Unstar again. Daemons do not sync stars with each other.
- Projects on TS hosts keep the device-local star in `projectFavorites`. On first load after upgrading, the app writes each locally starred RS project to the daemon once and drops it from the local list.
