#!/usr/bin/env bash
# Run from the checked-out build root after installing npm dependencies.
set -euo pipefail
mode=${1:?deploy or github}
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
      rust/crates/agents/src/{background/claude,background/claude.rs,subagents.rs} \
      rust/crates/agents/tests/{codex_native.rs,fixtures/fake_codex.rs,fixtures/claude-sdk-cli.cjs} \
      rust/crates/agents/src/{codex,codex.rs,acp.rs,rewind.rs} rust/crates/agents/tests/fixtures/{claude,codex}-*.jsonl | git hash-object --stdin)
    if [[ -n "$key" && -f "$stamp" && "$(cat "$stamp")" = "$key" ]]; then
      echo "Provider parity already passed for these inputs"
      exit 0
    fi
    ;;
  github) ;;
  *) echo "expected deploy or github" >&2; exit 2 ;;
esac

# CI mode makes a missing recording fail rather than letting Vitest create it on the host.
export CI=true
report=$(mktemp "${TMPDIR:-/tmp}/provider-parity.XXXXXXXX")
trap 'rm -f "$report"' EXIT
npm run test:unit --workspace=@getpaseo/server -- \
  src/server/agent/providers/claude/agent.sub-agent-replay.test.ts \
  src/server/agent/providers/claude/background-work.test.ts \
  src/server/agent/providers/claude/rs-worker.test.ts \
  src/server/agent/providers/claude/runtime-safety.test.ts \
  src/server/agent/providers/codex-interrupted-turn-terminals.test.ts \
  src/server/agent/providers/codex-app-server-agent.test.ts -t "for RS parity" --bail=1 \
  --reporter=default --reporter=json --outputFile.json="$report"
# A renamed or skipped recording can leave the other files green.
node - "$report" <<'JS'
const { testResults } = JSON.parse(require("node:fs").readFileSync(process.argv[2], "utf8"));
const required = {
  "claude/rs-worker": ["records Claude interrupted approval and in-flight resume for RS parity"],
  "codex-app-server-agent": [
    "records Codex runtime safety with loaded child threads for RS parity",
    "records plan approval and compaction for RS parity",
    "records Codex conversation for RS parity",
    "rewinds a legacy conversation with a bounded fork on Codex without thread/rollback for RS parity",
  ],
};
for (const file of [
  "claude/agent.sub-agent-replay", "claude/background-work", "claude/runtime-safety", "claude/rs-worker",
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

if [[ "$mode" = github ]]; then
  # The Rust job has already executed the Rust differential and Codex inventory tests.
  npm run test:unit --workspace=@getpaseo/server -- \
    src/server/agent/providers/codex-interrupted-turn-terminals.test.ts \
    src/server/agent/providers/codex-app-server-agent.test.ts \
    -t "Codex runtime safety|current thread's live background terminals|terminal list overtaken" --bail=1
  exit 0
fi

# Reuse the holder upgrade check's debug dependencies. The deploy profile is separate.
mkdir -p "$state"
(
  cd rust
  unset PASEO_BUILD_REVISION PASEO_BUILD_STAMP PASEO_BUNDLED_CLAUDE_WORKER
  export CARGO_TARGET_DIR="${RS_CI_TEST_DIR:-$state/holder-test}/target"
  export CARGO_TERM_COLOR=never
  cargo test -p paseo-agents --lib provider_parity -- --color never --format pretty
  cargo test -p paseo-agents --test codex_native -- codex_provider_parity_ --color never --format pretty
) | tee "$state/provider-parity.log"
# A filter matching no tests also exits successfully.
for case_name in claude_provider_parity_{tasks,subagents,runtime_safety,events,wakeups} \
  codex_provider_parity_{interrupted_terminals,runtime_safety,child_compaction,plan_compaction,conversation,conversation_rewind}; do
  grep -Eq "^test (.*::)?${case_name} [.][.][.] ok$" "$state/provider-parity.log" || {
    echo "error: Provider parity replay $case_name did not pass" >&2
    exit 1
  }
done
printf '%s\n' "$key" > "$stamp"
