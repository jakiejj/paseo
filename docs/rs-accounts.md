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
2. Routed calls get the intersection of caller authority and link authority ([connected hosts](connected-hosts.md#ownership-and-authority)). This replaces "a client token has full access on every host".
3. `access.*` RPCs: accounts list and update, invitations through LAN approval with chosen permissions, credential and account revoke, session evict. Advertise `daemonAccounts` once they all exist.
4. Avatars last. Hub external accounts (`upsert_external`, `policy.set`) only if the Hub runs against RS.

## Favorites

Favorites follow TS pins: a flag on the workspace, shared by everyone on the host, synced to every device.

- The daemon stores `favorite` on the workspace (`workspace.update { id, favorite }`). A favorite workspace is never auto-archived.
- The sidebar stars projects. A project row is a favorite when any workspace in it, on any host, has `favorite` set. A row can merge the same repository across cluster hosts ([project identity](project-identity.md)), so the union is what every device sees.
- Starring a project sets `favorite` on its main checkout on each connected RS host that has the project, or on its newest live workspace when a host has no main checkout. Unstarring clears `favorite` on every workspace of the project on every connected host.
- A host that is offline during an unstar keeps its flag and brings the star back when it reconnects. Unstar again. Daemons do not sync stars with each other.
- Projects on TS hosts keep the device-local star in `projectFavorites`. On first load after upgrading, the app writes each locally starred RS project to the daemon once and drops it from the local list.
