# Feature usage

Local counts of which features and RPCs get used, so unused ones can be removed. Counts stay on
the hosts that produced them. Nothing leaves the user's own hosts: no external service, and no
network call beyond the cluster itself.

## What is recorded

Ids and counts only. Never content, arguments, paths, prompts, token names, or identifiers of
agents, workspaces, or projects.

- **Daemon (RS):** every RPC method that runs on this host, keyed by method and caller kind.
  Caller kinds are the ones `Caller::kind()` reports: `client` (any device token, including the app
  and the CLI), `agent` (an agent's own token, which is how MCP tools reach the daemon), `peer`
  (another cluster host), and `internal`. The RS does not tell the app from the CLI today, so the
  readout cannot split them. Splitting needs the `Hello.client` name carried into `Caller`.
- **App:** UI feature ids from one typed registry, such as `sidebar.foldAll`, `composer.quoteReply`,
  `shortcut.<name>`. Each action point calls one helper.

The registry exists so "unused" can be computed. A feature that is not in the registry cannot be
reported as zero.

## Daemon storage

Code: `rust/crates/core/src/usage.rs`. File: `$PASEO_RS_HOME/feature-usage.json` (`Config::home`,
default `~/.paseo-rs`), written by `fsutil::write_private`: temp file, fsync, rename, mode `0600`.

- `Ctx::call_local` (`rust/crates/core/src/ctx.rs`) is the single dispatch point. After the
  permission check it bumps `rpc:<kind>:<method>`. `usage.*` methods are not counted, so the
  readout does not count itself.
- Counts accumulate in memory behind a `std::sync::Mutex`. The hot path is one map increment.
- A background task flushes about every 60 s and once more on shutdown. It writes only when
  counts changed, and serializes under the lock but writes outside it.
- Daily buckets (`YYYY-MM-DD`, UTC) are kept for 90 days, pruned on flush. All-time totals per key
  carry `count`, `firstUsedAt`, and `lastUsedAt` (epoch ms).
- A file that fails to parse is renamed to `feature-usage.json.corrupt` and a fresh one starts.
  Usage data never stops the daemon.

Keys are `rpc:<kind>:<method>` for daemon counts and `ui:<feature id>` for app counts.

## Client batching

The app keeps an in-memory buffer and sends `usage.features.record` to the host about every 30 s,
or when the buffer fills. Params: `{ counts: [{ id, n }] }`. The buffer holds at most 500 distinct
ids while the host is offline; new ids past that are dropped, and existing ids keep counting.

The app sends only when the host advertises the `usageFeatures` capability. The RS advertises it
with `reg.capability(...)` (`Welcome.capabilities`); the TS clients expose it as
`server_info.features.usageFeatures`. Against an older host the helper is a no-op. Protocol fields
stay optional, per [protocol-compatibility.md](protocol-compatibility.md).

RS method names are `noun.verb` (`ClientMsg.call`). The `.request`/`.response` names in
[rpc-namespacing.md](rpc-namespacing.md) are the TS client's wire names, which the compat gateway
(`rust/compat-gateway`) translates. This feature uses the RS names, `usage.features.record` and
`usage.features.report`.

## Readout

```
paseo usage features [--since 30d] [--unused] [--host <h> | --all-hosts]
```

The binary is `paseo` (`rust/crates/daemon`). `usage.features.report` takes an optional window in
days and returns each key with its count, and `lastUsed` (the bucket day for windowed queries, the
exact time for all-time).

- Default: rows of `id  count  lastUsed`, sorted by count descending.
- `--unused`: every registry id and every RPC method that has zero uses in the window.
- `--all-hosts`: asks each cluster host and sums by key.

## Non-goals

- No per-user or per-agent breakdown.
- No timing, latency, or error data.
- No upload anywhere.
