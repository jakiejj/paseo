# Accounts and shared state on Paseo RS

Paseo RS has one user today: every device token gets full access on every cluster host. The TypeScript daemon has accounts, permissions and invitations ([permissions](permissions.md)). This doc is the plan for reaching parity without a migration later, and it records which state is shared and which is per device.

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

1. Classify every RPC with one permission from the [permissions table](permissions.md#permissions), enforced at the registry. A test fails when a registered method has no permission.
2. Routed calls run with the caller's grants, checked on the host that runs them. See [routed authority](#routed-authority). This replaces "a client token has full access on every host".
3. `access.*` RPCs: accounts list and update, invitations through LAN approval with chosen permissions, credential and account revoke, session evict. Advertise `daemonAccounts` once they all exist.
4. Avatars last. Hub external accounts (`upsert_external`, `policy.set`) only if the Hub runs against RS.

### Routed authority

An RS cluster is one trust domain. Members hold every token hash and can propose tokens to the cluster record, so a per-member permission ceiling would limit nothing. The link authority of a live member is therefore every permission, and routed authority reduces to this rule: the host that runs a call intersects the grants the caller arrived with and its own copy of the caller's account.

**What travels.** `Caller::Client` and `Caller::Agent` gain `grants: Option<Grants>`, a set of [permissions](permissions.md#permissions), and `Caller::Agent` gains `account_id`. The host that authenticates the token fills `grants` with the account's permissions intersected with any ceiling on the token. `cluster.forward` already carries the caller verbatim, so nothing else changes on the wire. Relay hops do not touch it, and `check_origin` keeps pinning agent and peer callers to their first hop.

**Who checks.** Only the host that runs the handler, where `forward_call` reaches its local branch (calls, subscriptions, and the agent callbacks in `cluster/src/dispatch.rs`). It replaces `caller.grants` with `sent ∩ local_account(account_id) ∩ link_ceiling(peer)` before `call_local`, and the registry then checks one field for every caller. The origin does not check: the method's classification belongs to the target's build, which can be newer. A missing or revoked account on the target yields no grants. `link_ceiling` is all permissions for a live member, and it stays as the seam for a future TS-style connected-host link that has a real ceiling.

**Replication.** Accounts replicate as `account/<id>` entries in the cluster record: label, service, permissions and `revoked_at`, newest write wins, revocation is a tombstone, and `owner` stays seeded and never travels. A token imported before its account arrives has no authority until the account does. Revocation and downgrades reach a host with the flood (seconds), or within the 5-minute anti-entropy if the flood missed it. A partitioned host keeps the old grants until it reconnects, as it does for token revocation today. Because the target intersects with its own copy, a call from an origin whose copy is stale still gets the new grants once the target has them. When an account entry changes, each host cuts connections on that account's tokens and ends `cluster.forward` subscriptions carrying it, so they reopen under the new grants. Calls already running finish.

**Agents.** Agent tokens never replicate. An agent reaches host B only as a forwarded `Caller::Agent` from its own host. Its token records the `account_id` of whoever started it: the prompt's account for `agent.create`, the parent's for a child, the creator's for a schedule or heartbeat. Its grants are the agent preset intersected with that account, and B applies the same intersection plus the existing workspace scope rule. Agent tokens issued before Phase 2 have a null account and resolve to `owner` locally, since every account was `owner` then.

**Older peers.** Older builds send no `grants`, and the Phase 1 `serde` default turns a missing `account_id` into `owner`, so an absent field must never mean authority. A target receives a caller without `grants` as `owner` only while its record has no account but `owner`, when no other authority can exist. Once it has another account, it refuses the call and names the host to update. Older builds cannot parse an `account` entry, so `access` refuses to create the first non-`owner` account while any live member lacks the `cluster_accounts` capability, and `/cluster/accept` refuses a joiner without it once account entries exist.

**How TS differs.** A TS daemon admits each virtual session under the physical link's principal and intersects it with the `sessionPermissions` the origin sent at session open ([connected hosts](connected-hosts.md#ownership-and-authority)). B never sees A's accounts, so the link ceiling does the real work and A closes channels when grants change. RS clusters share accounts, check every call rather than every session, and have no meaningful link ceiling. Hosts that do not trust each other should connect as TS-style connected hosts, not join one cluster.

Implementation, tests first:

- [ ] `Grants` and `effective_grants(sent, account, ceiling)`, unit-tested: a missing account and a revoked account give no grants, and a sent set wider than the account is narrowed.
- [ ] `grants` on `Caller::Client` and `Caller::Agent`, filled by `auth.rs` at verify time. `account_id` on agent tokens and `Caller::Agent`.
- [ ] Intersection in `forward_call`'s local branch, `forward_sub`, and the dispatch callbacks, with the legacy rule for a caller without `grants`.
- [ ] `EntryValue::Account`, gated on `cluster_accounts`. Cut connections and forwarded subscriptions when an account entry changes.
- [ ] Audit handlers that fan out with `Caller::Internal`: `as_sent` turns it into `Peer` with full authority, so a handler acting for a client must forward the client caller.

Tests (`rust/crates/daemon/tests/cluster.rs` two- and three-host fixtures):

- A viewer token on A reads `workspace.list` on B, and `agent.prompt` on B returns `forbidden`.
- A caller forwarded with `grants` wider than its account is denied on B.
- Downgrade an operator to viewer on C while A's link to C is cut: a write from A to B is denied once B has the entry, and an open subscription from A to B closes.
- An operator-started agent on A writes to B, and after a downgrade to viewer it is denied.
- A caller without `grants` is allowed while the record holds only `owner` and refused once it holds another account. Account creation is refused while an older member is live.

## Favorites

Favorites follow TS pins: a flag on the workspace, shared by everyone on the host, synced to every device.

- The daemon stores `favorite` on the workspace (`workspace.update { id, favorite }`). A favorite workspace is never auto-archived.
- The sidebar stars projects. A project row is a favorite when any workspace in it, on any host, has `favorite` set. A row can merge the same repository across cluster hosts ([project identity](project-identity.md)), so the union is what every device sees.
- Starring a project sets `favorite` on its main checkout on each connected RS host that has the project, or on its newest live workspace when a host has no main checkout. Unstarring clears `favorite` on every workspace of the project on every connected host.
- A host that is offline during an unstar keeps its flag and brings the star back when it reconnects. Unstar again. Daemons do not sync stars with each other.
- Projects on TS hosts keep the device-local star in `projectFavorites`. On first load after upgrading, the app writes each locally starred RS project to the daemon once and drops it from the local list.
