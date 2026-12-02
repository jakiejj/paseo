# v3 spec (proposal)

v3 takes Paseo RS from a build you run yourself to one other people install and keep. v1 and v2 could wipe data and needed a checkout to build. v3 ships signed apps, updates hosts in place, keeps data across versions, and removes the TypeScript-daemon paths from the app. The features it adds are the ones v2 left out: native adapters where ACP still falls short, voice, and the items dropped from the [DAEMON-SPEC selection sheet](DAEMON-SPEC.md), each up for a fresh decision.

Rules carried over: no compatibility with Paseo (TS), every host in a cluster runs the same build (D7), methods are defined once in the registry (D2), and no users or roles (D6). One rule changes: **from v3.0 on, an upgrade keeps data** (W2).

## Summary

| ID  | Item                                            | Replaces                          | Priority  |
| --- | ----------------------------------------------- | --------------------------------- | --------- |
| W1  | Signed releases for iOS, macOS and Android      | v1/v2 local builds                | P1        |
| W2  | Migrations: upgrades keep data                  | V12 schema version check (wipe)   | P1        |
| W3  | Cluster-wide updates                            | D7 "same build", manual upgrades  | P1        |
| W4  | Rust-only app                                   | D10 overlay (`.rust.ts` siblings) | P1        |
| W5  | Secrets in the OS keychain                      | tokens in AsyncStorage and SQLite | P1        |
| W6  | Native Codex adapter: task control              | V9 `agent.task.stop` unsupported  | P2        |
| W7  | Summaries without a Groq key                    | spec 2.17 single Groq call        | P2        |
| W8  | Dictation and voice mode                        | spec 7.1, 7.2                     | P2        |
| W9  | Desktop for Linux and Windows                   | v2 macOS only                     | P2        |
| W10 | Agents move with their workspace                | V8 "agents do not move"           | P3        |
| W11 | Dropped features, decided again                 | spec 5.1–5.3, 3.8b/c, 7.5, 7.6    | P3        |
| W12 | Small items                                     | various                           | as needed |

Stays deferred past v3: Raft for the cluster record (V10's reason still holds), a native Claude adapter (its control protocol is undocumented), a plugin UI runtime (V11 hooks cover automation), and local speech models (7.3) unless W8 asks for offline use.

---

## W1. Signed releases for iOS, macOS and Android

**Proposal:** one tag builds and signs every client.

- **iOS:** TestFlight build of the `rust` variant (`sh.paseo.rs`). Needs Xcode 26, so the Mac build host moves to macOS 15.6 or later. Push stays on ntfy (no APNs, as decided for v1); the ntfy iOS app delivers the notification and deep-links into Paseo RS.
- **macOS desktop:** Developer ID signing and notarization of the app with the bundled `paseo`, `paseo-daemon` and `pty-holder` binaries. Each binary is signed with the hardened runtime; `pty-holder` gets no extra entitlements.
- **Android:** a release-signed APK attached to the GitHub release, plus F-Droid metadata for the `rust` variant. Play Store waits until there is demand.
- **CI:** the Rust workflow builds the daemon for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` with the `et` feature, once CI can read the et-tunnel repository (deploy key or making it public).

**Why:** today every install is a local build from a checkout, so nobody else can use it.

**Cost:** mostly pipeline work, ~1 week. Blocked on an Apple Developer Program membership (TestFlight and Developer ID) and the Xcode 26 host.

## W2. Migrations: upgrades keep data

**Proposal:** replace V12's "rename the database and start empty" with ordered migrations.

- Each crate that owns tables keeps a numbered list of SQL steps next to its `CREATE TABLE` setup. `PRAGMA user_version` holds the highest applied step per database; the daemon applies the missing ones in one transaction at start.
- A database from a newer build is never opened: the daemon refuses to start and names the version, so a downgrade cannot corrupt it.
- The v2 → v3.0 step is the last wipe. From v3.0 on, a schema change without a migration fails a test (`crates/core/tests/migrations.rs` builds the database at every past version and upgrades it).
- Cluster membership and tokens survive, so an upgrade no longer means re-joining.

**Why:** W1 puts the app in other people's hands; wiping their agents and tokens on update is not acceptable once they rely on it.

**Cost:** ~1k Rust plus the discipline of one migration per schema change.

**Status:** built, with one difference: several crates share `paseo.db`, so a `schema_migrations` table holds the applied step count per crate and `PRAGMA user_version` holds the file format (`db::FORMAT_VERSION` = 3) instead of a single step number. Each table-owning crate (core, workspaces, terminals, agents, threads, forge, cluster, plus `db` for `kv`) exports `MIGRATIONS` (step 1 = the v2 schema as baseline, the old add-missing-column checks folded into it); `paseo_daemon::migrations()` lists them and `build` applies all missing steps in one immediate transaction before any crate opens its tables. A newer format, or a crate with more steps than this build knows, is refused with the version named and the file untouched. Format 2 and unstamped v1 files are moved to `paseo.db.<version>.bak` (the last wipe). Steps are Rust `fn(&Connection)`, so the baseline can keep its FTS backfill. `crates/core/tests/migrations.rs` covers the mechanism (baseline, upgrade from every past step with rows kept, rollback of a failed run, refusals); `crates/daemon/tests/migrations.rs` pins each real step's resulting schema in `migrations.lock` (an edited released step fails; `PASEO_UPDATE_MIGRATIONS=1` records new ones) and upgrades a database from every past step.

## W3. Cluster-wide updates

**Status:** done, with these differences. `daemon.update.check`, `daemon.update.apply {version}` and `cluster.update {version}` are in `crates/daemon/src/update.rs`. The feed is `[update] feed` (unset, so updates are off) and lists per `<arch>-<os>` target a URL, sha256 and ed25519 signature over `paseo-release\n{version}\n{target}\n{sha256}\n`. `RELEASE_PUBLIC_KEY` is a placeholder that makes apply refuse until a real key is set before a release; `[update] public_key` overrides it for tests. Apply swaps the binary atomically (old one kept as `.prev`), shuts down gracefully and re-execs the new binary in place with the same pid, falling back to exit code 75 for systemd/launchd; the desktop manager has no exit-code restart, so it relies on the pid staying the same. `cluster.update` goes farthest host first and this host last, waits for each host to show reachable on the new version in `host.list`, and stops at the first failure. A mixed cluster now links and routes (the build check is gone); `host.list` reports each host's `version` and `update_required`. Read-only mode for a host that is behind is not enforced: it is reported only.

**Proposal:** D7 requires every host to run the same build. v3 makes that cheap to keep.

- `daemon.update.check` and `daemon.update.apply {version}` download the release binary for the host's target, verify its signature against a key built into the binary, and swap it in. The pty-holder keeps terminals alive across the restart (V6).
- `cluster.update {version}` runs the update host by host, waiting for each host to rejoin before the next. A host that fails stays on the old version and the rollout stops.
- A host on another version joins the cluster read-only and shows "update required" in the app, so a mixed cluster during a rollout stays usable.
- The desktop app updates its bundled daemon with its own update; standalone hosts use `daemon.update.apply`.

**Why:** a five-host cluster is five manual upgrades today, and a host left behind stops talking to the rest.

**Cost:** ~1.5k Rust, plus a signing key and a release feed.

## W4. Rust-only app

**Proposal:** make the `rust` variant the app.

- Delete the TypeScript-daemon paths the overlay replaces: `host-runtime`, `session-store`, `directory-sync`, `replica-cache` and the old-client calls in the adapter. Each `.rust.ts` sibling becomes the base file, and `PASEO_RS_ADAPTER` and `rust-overlay-exports.test.ts` go.
- The app keeps its name and ID if this ships as Paseo's successor, or stays `sh.paseo.rs` if both live side by side. That is an open question below.

**Why:** two implementations behind one import path double every app change and keep dead code in the bundle.

**Cost:** mostly deletion. Needs the decision on whether the TS daemon keeps shipping.

## W5. Secrets in the OS keychain

**Proposal:** cluster client tokens move to `expo-secure-store` on iOS and Android and to the OS keychain (`safeStorage`) on desktop. On hosts, the Groq key and forge tokens move from SQLite to the OS keychain where one exists (macOS Keychain, Secret Service on Linux), with the SQLite row as the fallback on headless Linux.

**Why:** a client token is full access to every host in the cluster.

**Cost:** ~0.5k TS, ~0.5k Rust.

**Status:** built, with these differences. App: `packages/app/src/clusters/token-storage.{ts,native.ts,electron.ts}` picks the token store by Metro extension: `expo-secure-store` (`AFTER_FIRST_UNLOCK`, key characters outside `[A-Za-z0-9._-]` become `_`) on iOS/Android, a new `window.paseoDesktop.secrets` bridge on Electron (main process encrypts each value with `safeStorage` into `userData/secrets.json`, `packages/desktop/src/features/secret-store.ts`; writes fail when `safeStorage` is unavailable), and AsyncStorage on browser web. A token still in AsyncStorage moves to the secure store on its first read (`secret-storage.ts` `moveOnRead`). Not done: the entry host profile still carries the token as its password in the host registry (`@paseo:daemon-registry`, AsyncStorage), like every host password; moving host passwords is the remaining step. Host: `paseo_core::secrets` (`SecretStore` trait; `SqliteSecrets` on the `kv` table; a `keyring` 3 backend on macOS Keychain, Secret Service via zbus on Linux, Credential Manager on Windows), opened once per daemon by `secrets::for_ctx` and kept in `ctx.services`. The keychain is probed at start (10 s timeout); if it does not answer, SQLite is used for the daemon's lifetime, so a value never splits across the two. `[secrets] store = "sqlite"` skips the keychain; tests call `secrets::use_sqlite(ctx)`. Keychain items are service `sh.paseo.rs`, account `<key>@<daemon home>`. A kv value moves to the keychain on first read. Only the Groq key uses it: forge auth is `gh`'s own (Paseo stores no forge token). `cluster.link_secret` stays in `kv`.

## W6. Native Codex adapter: task control

**Proposal:** V9 shipped steering over ACP, but the ACP adapters do not publish task ids, so `agent.task.stop` is unsupported. Build the native Codex adapter V9 described: `codex app-server` over its documented JSON-RPC, behind the ACP-shaped trait from D4. It brings `agent.task.stop` and background-task listing for Codex. Claude stays on ACP.

Skip this if the ACP adapters publish task ids to all clients by the time W1–W5 ship.

**Cost:** ~4k Rust.

**Status:** built, with these differences. `crates/agents/src/codex.rs` (+ `codex/items.rs`) runs `codex app-server` and serves the daemon an in-process ACP connection (`Conn::in_process`), so the runtime is unchanged. It is selected per provider by `[agents.providers.codex] adapter = "native"` (default `acp`), not `[providers.codex]`. It covers prompt, cancel (`turn/interrupt`), steer (`turn/steer`; outside a turn it returns `promptRequired`), command/file/permission approvals, `requestUserInput` and MCP form elicitations, modes (read-only / auto / full-access), model and reasoning effort as config options, timeline items, resume via `thread/resume`, and background terminals. Background tasks go through a Paseo ACP extension (`_paseo/tasks`, `_paseo/task/stop`, advertised as `_meta.paseo.backgroundTasks`), which gives the `background_tasks` capability and the new `agent.tasks` plus `agent.task.stop` methods; the running turn's foreground commands are not listed. Not done: `serverRequest/resolved` withdrawals are not propagated to pending permission prompts; one Codex thread per app-server process. Tests: `crates/agents/tests/codex_native.rs` against the scripted `paseo-fake-codex` binary.

## W7. Summaries without a Groq key

**Status:** built. `[llm] base_url` + `model` (key from `api_key` / `api_key_env` only; none needed for a local server; the Groq key is never sent there; the keychain move is left to the secrets work). paseo-agents provides `ProviderLlm`: a hidden adapter session on the agent's provider (temp dir, no MCP servers, no client capabilities, permissions refused, transcript deleted), never an agent. Routing is `Ctx::generate_json` in core. Differs: the order is a configured `[llm]` / Groq key first, then the agent's provider, then a peer with a key; the provider is used only for summary seeds and workspace auto-names (agent titles and the full-seed earlier-items summary stay key-only, to avoid a session per new agent).

**Proposal:** structured generation (summary seeds, workspace auto-name) can use any of:

- the Groq key, as today;
- any OpenAI-compatible endpoint (`[llm] base_url`, `model`, key in the keychain), which also covers local servers such as Ollama;
- the agent's own provider: the daemon starts a short-lived agent on the source agent's provider with no tools and asks it for the summary.

The default is the agent's own provider, so summary seeds work for everyone with no setup.

**Why:** the summary seed mode is the reason to fork a long conversation, and today it fails without a key most people do not have.

**Cost:** ~0.8k Rust.

## W8. Dictation and voice mode

**Proposal:** bring back dictation (7.1) through the same `[llm]` key and endpoint choice as W7, starting with Groq Whisper. Voice mode (7.2: spoken replies, VAD, barge-in) follows only if dictation gets used. Local speech models (7.3) stay out unless offline use is requested.

**Cost:** dictation ~2k Rust and app; voice mode another ~4k.

## W9. Desktop for Linux and Windows

**Proposal:** Linux AppImage and `.deb` first, since the daemon already runs there. Windows needs the pty-holder ported to ConPTY and named pipes and the hooks run through `cmd`/PowerShell; it comes after Linux and only if asked for.

**Cost:** Linux ~2 days of packaging. Windows ~2k Rust for the holder plus testing.

## W10. Agents move with their workspace

**Status:** done. `workspace.move {agents: "handoff"}` (default `stay`) refuses with `conflict` before bundling while an agent in the workspace is `starting`, `running` or `blocked`, naming each; after the move every unarchived agent (idle, error or closed) gets `agent.handoff` with seed mode `full`. A failed handoff does not fail the move: `Moved.agents` lists `{id, to?, error?}` per agent. The app's move sheet has a "Hand off agents" switch.

**Proposal:** V8 moves a workspace and leaves the agents behind, offering a seeded fork. v3 adds `workspace.move {…, agents: "handoff"}`: after the move, each idle agent is handed off (V1) to the same provider and model on the target host, with mode `full`. Running agents block the move until they finish or are cancelled.

**Cost:** ~0.3k Rust; it composes V1 and V8.

## W11. Dropped features, decided again

These were dropped in v1. They are listed so each gets an explicit call for v3; the default is to keep them dropped.

| ID   | Feature                                   | Note                                                                   |
| ---- | ----------------------------------------- | ---------------------------------------------------------------------- |
| 5.1  | Schedules (cron)                          | V11 hooks plus system cron cover most uses                             |
| 5.2  | Heartbeats                                | needs 5.1                                                              |
| 5.3  | Service proxy and ports                   | the largest of the set; ET tunnels cover port access for one user      |
| 3.8b | GitLab forge                              | V7's forge trait makes each forge ~1.5k                                |
| 3.8c | Gitea forge                               | same                                                                   |
| 7.5  | Browser tools (MCP to the client browser) | needs the desktop app as the browser host                              |
| 7.6  | Usage reports                             | ACP adapters report token usage; a per-agent total is cheap, a report is not |

## W12. Small items

| Item                         | Proposal                                                                                                    |
| ---------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Cross-host search ranking    | `agent.search` returns a score so the app can merge hosts by relevance instead of by host order            |
| Diagnostics bundle           | `daemon.diagnostics` zips the log, config (secrets removed) and version info for a bug report               |
| Mobile ET field test         | test direct ET on cellular and across network changes; fix what roaming breaks                              |
| Seed mode per provider limit | warn in the fork sheet when a `full` seed exceeds the target model's context                                |
| Hooks on more events         | `agent_started`, `permission_requested`, `checkout_changed`                                                 |

**Status (Hooks on more events):** done. `agent_started` fires on agent create (`agent.started`), `permission_requested` on every permission request (`agent.permission` now carries `workspace_id`; `PASEO_PERMISSION` has the title), `checkout_changed` whenever a workspace's stored branch changes (`workspace.checkout_changed`: `git.checkout`, a rename, or a switch the `git.status` watcher saw; `PASEO_BRANCH` has the branch).

**Status (Cross-host search ranking):** done. `agent.search` hits carry `score` (FTS5 bm25 negated, higher is better) in place of `rank`; the Command Center Messages tab merges every host's hits by it. bm25 weighs terms by their rarity in each host's own index, so scores from different hosts share a scale but are not exactly comparable.

**Status (Diagnostics bundle):** done, as a `.tar.gz` instead of a zip. `daemon.diagnostics {path?, log_lines?}` bundles `info.json` (version, protocol, OS/arch, compiled features, capabilities), `status.json`, `config.toml` with secret-looking keys and URL credentials redacted, and the log tail (into `daemon.log.1` after a rotation). It writes to `path` on the daemon's machine or returns the bundle base64; `paseo daemon diagnostics [-o FILE]` saves it where the CLI runs.

**Status (Seed mode per provider limit):** not built. The model catalog (`provider.list` `Choice`) has no context window, and adapters report none, so there is nothing to compare the seed against.

---

## Order

1. **v3.0:** W2 and W5 first (they change what is stored), then W1 and W4.
2. **v3.1:** W3, W7, W9 Linux.
3. **v3.2:** W6, W8 dictation, W10, and whatever W11 keeps.

## Selection sheet

| ID  | Item                            | KEEP | DROP / later |
| --- | ------------------------------- | ---- | ------------ |
| W1  | Signed releases                 | [ ]  | [ ]          |
| W2  | Migrations                      | [ ]  | [ ]          |
| W3  | Cluster-wide updates            | [ ]  | [ ]          |
| W4  | Rust-only app                   | [ ]  | [ ]          |
| W5  | Secrets in the keychain         | [ ]  | [ ]          |
| W6  | Native Codex adapter            | [ ]  | [ ]          |
| W7  | Summaries without a Groq key    | [ ]  | [ ]          |
| W8  | Dictation and voice             | [ ]  | [ ]          |
| W9  | Linux and Windows desktop       | [ ]  | [ ]          |
| W10 | Agents move with workspace      | [ ]  | [ ]          |
| W11 | Dropped features (mark per row) | [ ]  | [ ]          |
| W12 | Small items (mark per row)      | [ ]  | [ ]          |

## Open questions

1. **Apple Developer Program:** W1 needs a paid membership for TestFlight and Developer ID notarization. Join, or keep iOS on the simulator and macOS unsigned?
2. **Paseo RS and Paseo:** does Paseo RS replace Paseo (same app ID, TS daemon retired) or ship beside it? This decides W4's app ID and whether the TS paths can go.
3. **et-tunnel in CI:** give CI a deploy key for the private repository, or make it public?
4. **W11:** which dropped features come back, if any?
5. **Windows:** in v3, or Linux only?
