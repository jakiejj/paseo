# Plugins and usage reports

Scope: a plugin system for the Rust daemon, plus Rust ports of the plugins that matter most, starting with quota lookup. Closes `DAEMON-SPEC.md` §7.4 and §7.6 for v1. No Node on the host.

## Decisions

- **The plugin interface is Rust.** Contributions are Rust traits in a `paseo-plugin` crate (`UsageSource`, `Tunnel`, `WorktreeHook`) plus provider launch entries. There is no TS or JS interface.
- **Built-in plugins are compiled into the daemon.** Each TS plugin in `plugins/` that we keep becomes a Rust module implementing those traits. The TS code and its tests are the spec; port with `rust-anything` (record → port → diff → gate). The daemon's signature covers them; nothing else is signed.
- **External plugins are Rust binaries built on the same crate.** The author implements the traits and calls `paseo_plugin::serve(MyPlugin)` from `main`. The crate hides the stdio JSON-RPC protocol, so moving a built-in out (or in) needs no code change. A crashing plugin cannot take the daemon down, and it may use any rustc version.
- **No dynamic libraries.** Rust has no stable ABI, an in-process crash kills every agent, and the hardened runtime on macOS rejects libraries signed by another team.
- **Signing.** A plugin built with `cargo build` or `cargo install` runs as is (the linker ad-hoc signs it on Apple Silicon; library validation does not apply to child processes). A downloaded binary carries the quarantine flag and needs notarization or `xattr -d com.apple.quarantine`. Linux has no signing.
- **Not compatible with TS plugins.** The old `plugin-process-protocol.ts` is not implemented and the daemon never loads JS, so no Node, esbuild or bundler on the host.
- **No plugin UI in v1.** `index.client.tsx` contributions stay deferred (V3-SPEC). The app's existing usage screens are reused through the adapter.
- **Deferred:** WASM plugins, plugin registries/catalog, plugin RPC subscriptions, agent tools and MCP servers from plugins, provider plugins that are not ACP.

## Contribution kinds (v1)

| Kind                 | Trait in `paseo-plugin`                                                                                                                     | Wire methods (hidden by the crate)                             |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| Usage source         | `trait UsageSource { id, label, icon, providers; discover(scope) -> Vec<Account>; fetch(input) -> Report }`                                 | `usage.discover`, `usage.fetch`                                |
| Agent provider (ACP) | a `Provider` launch entry in `providers.rs`                                                                                                 | manifest `[[providers]]` with `command`, `args`, `env`; no RPC |
| Tunnel               | `trait Tunnel { open(target) -> url stream; close }`                                                                                        | `tunnel.open`, `tunnel.close`, `tunnel.event` notification     |
| Workspace hook       | `on_worktree_created(path, source)`                                                                                                         | `hook.worktree_created`                                        |
| Speech engine        | `trait SpeechEngine { id; turn_detector(site); speech_to_text(site); text_to_speech(site); models(); model_for(part, site) }` (`speech.rs`) | none: built-in only, since audio runs per 30 ms frame          |

Lifecycle hooks the daemon already has (V11) stay as they are; this adds the worktree hook only because `worktree-include` needs it.

## Crate and config

- `paseo-plugin` (`rust/crates/plugin`): the traits, report types and `serve()`. Small, no daemon dependencies, the only crate an external plugin depends on.
- `paseo-plugins` (`rust/crates/plugins`): the registry, the external plugin host and the built-in plugins under `src/builtin/<id>/`.
- Config:

  ```toml
  [plugins]
  enabled = true                 # master switch; built-ins honour it too
  [plugins.claude-usage]
  enabled = false                # turn one off
  [plugins.my-quota]
  command = "/opt/my-quota/bin/plugin"
  args = []
  env = {}
  ```

  An entry with `command` is external. An entry without it configures a built-in.

- External manifest: the program answers `initialize` with `{id, name, version, contributes: {usage_sources: [...], providers: [...], tunnels: [...], hooks: [...]}}`. No manifest file on disk.

## External plugin host

- One child process per enabled external plugin, started lazily on first use, in its own process group (reuse `agents::procs`), stopped after 10 min idle and on daemon shutdown.
- Framing: newline-delimited JSON-RPC 2.0 on stdin/stdout; stderr goes to `$PASEO_RS_HOME/logs/plugins/<id>.log` (rotated like the daemon log).
- Timeouts: `initialize` 10 s, each call 30 s. Exit or timeout marks the plugin `failed` with the reason; the next use restarts it with backoff (1 s, 5 s, 30 s, cap 5 min).
- Requests from plugin to daemon: none in v1. Plugins get what they need from the call params (scope, env, home).
- Trust: same as before. External plugins run unsandboxed as the daemon user. Only the host owner can add them (config file), never an RPC from a phone.

## RPCs

Permissions follow `docs/permissions.md`: listing is `client`, changing is `admin`.

| Name                               | Kind  | Perm   | Shape                                                                                                                     |
| ---------------------------------- | ----- | ------ | ------------------------------------------------------------------------------------------------------------------------- |
| `plugin.list`                      | call  | client | `{}` → `{plugins: [{id, name, builtin, enabled, status: "ok"\|"failed"\|"stopped", error?, contributes}]}`                |
| `plugin.enable` / `plugin.disable` | call  | admin  | `{id}` → plugin entry; writes `config.toml`                                                                               |
| `plugin.reload`                    | call  | admin  | `{id?}` → restarts external plugins, re-reads config                                                                      |
| `plugin.logs`                      | call  | admin  | `{id, tail?}` → `{lines}`                                                                                                 |
| `usage.list`                       | call  | client | `{force?, ids?, agent_id?}` → streams one `usage.report` event per report on the call's channel, then returns `{reports}` |
| `usage.report`                     | event | client | a report entry; also pushed when a turn's rate-limit event updates a cached report                                        |

Report entry, snake_case on the wire, same fields as the TS `UsageReportEntry` so the adapter maps it one to one:
`{id, source_id, source_label, icon?, account: {label?}, fetched_at, successful_at?, default_enabled?, provider_instances?: [{id, label}], report: {status: "available", plan_label?, observed_at?, windows, balances?, details?} | {status: "unavailable", problem} | {status: "error", error}, last_successful?, login_errors?}`.

Behaviour copied from `packages/server/src/server/plugins/usage-sources/index.ts`:

- `discover` per source with the global scope, plus a session scope per running agent when `agent_id` is set; accounts dedupe by `key`.
- Reports cache for 5 minutes per `(source, account key)`; `force` bypasses it. A failed fetch keeps `last_successful`.
- Sources run in parallel; one slow source never delays the others' events.
- Cluster: `usage.list` routes like other host-scoped calls. The app asks each host; reports are never merged across hosts.

## Built-in ports (v1)

In order. Each port lands with its TS tests translated to Rust and a `rust-anything` diff against the TS output on recorded fixtures.

1. **`claude-usage`** from `plugins/claude-usage-source` (1.1k TS lines). Stores: `~/.claude/.credentials.json` and the macOS keychain item. Calls `api.anthropic.com/api/oauth/usage` and `/oauth/profile`. Pi and OMP stores follow in a later pass.
2. **`codex-usage`** from `plugins/codex-usage-source` (0.7k). Store: `$CODEX_HOME/auth.json`; without that file, the login is read through a short-lived `codex app-server`, since only Codex can read the OS keyring. OpenCode and Pi stores later.
3. **Rate-limit events.** Claude and Codex turns already report rate limits over ACP; feed them into the cache and push `usage.report` (replaces `status.usage_report_changed`).
4. **ACP providers** as built-in launch entries, like Antigravity: `fx` (`fx acp`), `hoplite` (`hoplite acp`), `hermes`, `goose`. Each shows up only when its CLI is on `PATH`. Port mode and model mappings only where ACP doesn't report them.
5. **`worktree-include`** (0.2k): copy ignored files named in `.worktreeinclude` into new worktrees, through the worktree hook.
6. **`cloudflared-tunnel`** (0.2k), then `tailscale-funnel` (0.4k), through the tunnel contract.

The built-in `speech` plugin (`src/builtin/speech/`) has two speech engines for voice mode. `local`, the default for every part as in TS, runs Silero turn detection and the TS catalog of sherpa-onnx speech-to-text and text-to-speech models (`crates/speech-local`): models download to `$PASEO_LOCAL_MODELS_DIR` or `<home>/models/local-speech`, and run in the speech worker process (`paseo speech-worker`), never in the daemon. `openai` is the optional cloud engine (the OpenAI audio API or any `baseUrl` that speaks it), and `groq` speaks with Groq's Orpheus voices on the host's Groq key (text-to-speech only; not in TS). A cloud engine that hits its rate limit returns `paseo_plugin::RateLimited`. Voice mode in `paseo-extras` picks one engine per site from the speech settings, through `paseo_plugin::SpeechEngines` in `ctx.services`; an engine with `models()` gets its missing models downloaded and listed the same way whichever engine it is.

Not ported in v1: the other nine usage sources (copilot, cursor, grok, kimi, minimax, opencode-go, openrouter, zai and the Pi/OMP stores) and `muse-provider` (5k lines). Each usage source is a small follow-up once 1–2 set the pattern.

## App

- Adapter (`rust/app-adapter`): map `listUsageReports` onto `usage.list`, emitting each `usage.report` as `usage.list_reports.update`; map `listPlugins` onto `plugin.list`; set `features.usageSources` and `usage.enabled` from `server_info`. Remove the entries from `absent.ts`.
- The existing usage UI under `packages/app/src/usage/` renders the reports unchanged.

## Tests

- `paseo-plugins` unit tests: registry, config parsing, cache expiry, dedupe, parallel streaming.
- External host: a fake plugin binary built on `paseo-plugin` (like `paseo-fake-acp`) covering `initialize`, timeout, crash and restart backoff, stderr logging.
- Ported sources: the translated TS tests with recorded HTTP fixtures; no live calls in CI. Live checks are `#[ignore]` tests that read the real store.
- Daemon test: `usage.list` over the WebSocket returns streamed events then the final list.
- Adapter test: the app's usage view model receives the mapped reports.

## Work breakdown

Parallel after step 1:

1. `paseo-plugin` traits and `serve()`; `paseo-plugins` skeleton, registry, config, `plugin.*` RPCs.
2. External plugin host and fake plugin.
3. Usage engine: `usage.list`, cache, streaming, cluster routing, rate-limit feed.
4. `claude-usage` port.
5. `codex-usage` port.
6. ACP provider entries (fx, hoplite, hermes, goose).
7. Worktree hook and `worktree-include`.
8. Tunnel contract, `cloudflared-tunnel`, `tailscale-funnel`.
9. App adapter mapping.
10. Docs: `rust/API.md` plugins and usage sections, `rust/README.md` setup, `DAEMON-SPEC.md` §7.4/§7.6 status.
