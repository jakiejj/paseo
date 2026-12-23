#!/usr/bin/env bash
# Run from the checked-out build root after installing npm dependencies.
set -euo pipefail
mode=${1:?deploy, github or sync}
case "$mode" in
  deploy)
    # CI builds a detached commit. Stamp the exact inputs only after BOTH halves pass.
    state=${RS_CI_STATE:-$HOME/.paseo-rs/ci}
    stamp="$state/provider-parity.key"
    key=$(git ls-tree -r HEAD -- scripts/ci/provider-parity.sh package-lock.json \
      packages/server/package.json packages/server/src/server/agent/providers/claude \
      packages/server/src/server/agent/providers/codex* \
      packages/server/src/server/agent/{agent-sdk-types.ts,background-work,provider-subagents} \
      rust/crates/agents/src/{runtime.rs,runtime/holder/stop.rs,runtime/tasks.rs,runtime/tasks/worker.rs,runtime/tasks/worker} \
      rust/crates/agents/src/{claude_native,claude_native.rs,background/claude,background/claude.rs,subagents.rs} \
      rust/crates/agents/tests/{codex_native.rs,fixtures/fake_codex.rs,fixtures/claude-sdk-cli.cjs} \
      rust/crates/agents/src/{codex,codex.rs,acp.rs,rewind.rs,jj/shell.rs} rust/crates/agents/tests/fixtures/{claude,codex}-*.jsonl | git hash-object --stdin)
    if [[ -n "$key" && -f "$stamp" && "$(cat "$stamp")" = "$key" ]]; then
      echo "Provider parity already passed for these inputs"
      exit 0
    fi
    ;;
  github) ;;
  sync) npm run build:server-deps ;;
  *) echo "expected deploy, github or sync" >&2; exit 2 ;;
esac

# CI mode makes a missing recording fail rather than letting Vitest create it on the host.
export CI=true
report=$(mktemp "${TMPDIR:-/tmp}/provider-parity.XXXXXXXX")
trap 'rm -f "$report"' EXIT
npm run test:unit --workspace=@getpaseo/server -- \
  src/server/agent/providers/claude/agent.sub-agent-replay.test.ts \
  src/server/agent/providers/claude/background-work.test.ts \
  src/server/agent/providers/claude/rs-worker-events.test.ts \
  src/server/agent/providers/claude/rs-worker.test.ts \
  src/server/agent/providers/claude/runtime-safety.test.ts \
  src/server/agent/providers/codex-interrupted-turn-terminals.test.ts \
  src/server/agent/providers/codex-app-server-agent.test.ts -t "for RS parity" --bail=1 --maxWorkers="${VITEST_MAX_WORKERS:-2}" \
  --reporter=default --reporter=json --outputFile.json="$report"
# A renamed or skipped recording can leave the other files green.
node - "$report" <<'JS'
const { testResults } = JSON.parse(require("node:fs").readFileSync(process.argv[2], "utf8"));
const required = {
  "claude/rs-worker-events": [
    "ignores a denied result after cancellation of the same tool for RS parity",
  ],
  "claude/rs-worker": [
    "offers only an exact session Bash grant for RS parity",
    "declines unoffered session choices for RS parity",
    "records Claude interrupted approval and in-flight resume for RS parity",
    "keeps built-in SDK tools on old Claude during resume for RS parity",
    "custom paseo overrides built-in tools for RS parity",
  ],
  "codex-app-server-agent": [
    "records Codex runtime safety with loaded child threads for RS parity",
    "records plan approval and compaction for RS parity",
    "records Codex conversation for RS parity",
    "rewinds a legacy conversation with a bounded fork on Codex without thread/rollback for RS parity",
  ],
};
for (const file of [
  "claude/agent.sub-agent-replay", "claude/background-work", "claude/runtime-safety", "claude/rs-worker", "claude/rs-worker-events",
  "codex-interrupted-turn-terminals", "codex-app-server-agent",
]) {
  const result = testResults.find((row) => row.name.endsWith("/" + file + ".test.ts"));
  if (!result?.assertionResults.some((test) => test.status === "passed")) {
    throw new Error("No provider parity recording passed for " + file);
  }
  for (const title of required[file] ?? []) {
    if (!result.assertionResults.some((test) => test.title === title && test.status === "passed")) {
      throw new Error("Missing provider parity recording: " + title);
    }
  }
}
JS

if [[ "$mode" != deploy ]]; then
  # GitHub runs Rust replays in the Rust job. Sync runs them inline below.
  npm run test:unit --workspace=@getpaseo/server -- \
    src/server/agent/providers/codex-interrupted-turn-terminals.test.ts \
    src/server/agent/providers/codex-app-server-agent.test.ts \
    -t "Codex runtime safety|current thread's live background terminals|terminal list overtaken" --bail=1 --maxWorkers="${VITEST_MAX_WORKERS:-2}"
  if [[ "$mode" = github ]]; then exit 0; fi
fi

# Reuse the holder upgrade check's debug dependencies. The deploy profile is separate.
if [[ "$mode" = deploy ]]; then
  mkdir -p "$state"
  replay_log="$state/provider-parity.log"
  export CARGO_TARGET_DIR="${RS_CI_TEST_DIR:-$state/holder-test}/target"
else
  # Check the actual merge, including edits in a jj working copy.
  # Never read or publish the deploy cache key.
  replay_log="$report"
fi
(
  cd rust
  unset PASEO_BUILD_REVISION PASEO_BUILD_STAMP PASEO_BUNDLED_CLAUDE_WORKER
  export CARGO_TERM_COLOR=never
  cargo test -p paseo-agents --lib provider_parity -- --color never --format pretty
  cargo test -p paseo-agents --test codex_native -- codex_provider_parity_ --color never --format pretty
) | tee "$replay_log"
# A filter matching no tests also exits successfully.
for case_name in claude_provider_parity_{tasks,subagents,runtime_safety,events,wakeups} \
  provider_parity_bash_preserves_user_startup_and_restores_shims \
  codex_provider_parity_{withdrawn_sibling,interrupted_terminals,runtime_safety,child_compaction,plan_compaction,conversation,conversation_rewind}; do
  grep -Eq "^test (.*::)?${case_name} [.][.][.] ok$" "$replay_log" || {
    echo "error: Provider parity replay $case_name did not pass" >&2
    exit 1
  }
done
if [[ "$mode" = deploy ]]; then
  printf '%s\n' "$key" > "$stamp"
  exit 0
fi

# The scheduled merge runs outside GitHub Actions. Use this checkout for both drivers.
npm run build:claude-worker -w @getpaseo/server
export PASEO_TEST_CLAUDE_WORKER="$PWD/packages/server/dist/rs-claude-worker.mjs"
test -s "$PASEO_TEST_CLAUDE_WORKER"
unset PASEO_BUILD_REVISION PASEO_BUILD_STAMP PASEO_BUNDLED_CLAUDE_WORKER
(
  cd rust
  cargo test -p paseo-agents --test lifecycle -- claude_sdk_worker --exact --color never --format pretty
) | tee "$report"
grep -Fxq 'test claude_sdk_worker ... ok' "$report"

artifact() {
  local name=$1
  shift
  (cd rust && cargo "$@" -p paseo-daemon --message-format=json-render-diagnostics) |
    jq -r --arg name "$name" 'select(.reason == "compiler-artifact" and .target.name == $name and .executable != null) | .executable'
}
PASEO_PARITY_RS_BIN=$(artifact paseo build --bin paseo)
PASEO_PARITY_FAKE_ACP=$(artifact e2e test --test e2e --no-run)
test -x "$PASEO_PARITY_RS_BIN" && test -x "$PASEO_PARITY_FAKE_ACP" || {
  echo "Missing merge-built daemon or scripted ACP fixture" >&2
  exit 1
}
export PASEO_PARITY_RS_BIN PASEO_PARITY_FAKE_ACP
npm run test:parity --workspace=@getpaseo/server -- --bail=1 \
  --reporter=default --reporter=json --outputFile.json="$report"
node - "$report" <<'JS'
const { testResults } = JSON.parse(require("node:fs").readFileSync(process.argv[2], "utf8"));
const tests = testResults.flatMap(file => file.assertionResults);
for (const daemon of ["ts", "rs"]) {
  for (const scenario of [
    "paged catch-up returns the whole timeline across pages",
    "answering a permission after the turn was cancelled is rejected",
    "two permission requests can be pending at once",
  ]) {
    const title = daemon + ": " + scenario;
    if (!tests.some(test => test.title === title && test.status === "passed")) {
      throw new Error("Missing parity scenario: " + title);
    }
  }
}
JS

# The upgrade harness accepts a substring filter and exits zero for zero matches.
(
  cd rust
  cargo test -p paseo-daemon --features holder-fixture --test upgrade -- holder_fixture_routed_failover
) | tee "$report"
grep -Fxq 'test holder_fixture_routed_failover ... ok' "$report"

require_cases() {
  node - "$report" "$@" <<'JS'
const { testResults } = JSON.parse(require("node:fs").readFileSync(process.argv[2], "utf8"));
const tests = testResults.flatMap(file => file.assertionResults);
for (const state of process.argv.slice(3)) {
  if (!tests.some(test => test.title.includes(state) && test.status === "passed")) {
    throw new Error("Missing regression case: " + state);
  }
}
JS
}

(
  cd packages/server
  npx vitest run src/server/connected-hosts/hosts.e2e.test.ts --bail=1 \
    -t "routed PTY accepts" --reporter=default --reporter=json --outputFile.json="$report"
)
require_cases "routed PTY accepts SGR input after resize and ignores legacy mouse messages"

# Exercise host update recovery without a paired device or a release feed.
npm run test -w @getpaseo/app -- --project unit --bail=1 \
  src/runtime/host-updates.test.ts src/runtime/host-discovery.rust.test.ts \
  src/screens/settings/host-page.test.tsx \
  -t "one result per destination|offline update once|scopes failover|external trial ending" \
  --reporter=default --reporter=json --outputFile.json="$report"
require_cases "one result per destination" "offline update once" "scopes failover" \
  "external trial ending in pass" "external trial ending in fail"

# These xterm pointer fixtures assert Linux behavior. Prefer an installed
# browser on sync hosts without Playwright's downloaded headless shell.
if [[ $(uname -s) == Linux ]]; then
  if [[ -z ${PASEO_TEST_CHROMIUM:-} ]] && command -v google-chrome >/dev/null; then
    export PASEO_TEST_CHROMIUM
    PASEO_TEST_CHROMIUM=$(command -v google-chrome)
  fi
  npm run test:browser -w @getpaseo/app -- --bail=1 \
    src/terminal/runtime/terminal-emulator-runtime.browser.test.ts \
    -t "sends xterm SGR|ordinary shell clicks" \
    --reporter=default --reporter=json --outputFile.json="$report"
  require_cases "sends xterm SGR" "ordinary shell clicks"
else
  echo "SKIP Linux-only xterm pointer cases"
fi
