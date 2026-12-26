import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFileSync, spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  realpathSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { relative as relativePath } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { runInNewContext } from "node:vm";

import { PUBLISH_WORKSPACES } from "./publish-release-packages.mjs";

const repoRoot = new URL("../", import.meta.url);
// rs-ci.sh leaves its main watcher in a sleep that holds the test's output open until it ends.
process.env.RS_CI_WATCH_SECS ??= "1";
// Ruby parses the workflow YAML and runs the Fastlane tests; hosts without it skip those checks.
const hasRuby = spawnSync("ruby", ["--version"]).status === 0;
const ciWorkflowPath = new URL(".github/workflows/ci.yml", repoRoot);
const dockerWorkflowPath = new URL(".github/workflows/docker.yml", repoRoot);
const dockerfilePath = new URL("docker/base/Dockerfile", repoRoot);
const nixWorkflowPath = new URL(".github/workflows/nix.yml", repoRoot);
const desktopPackagesWorkflowPath = new URL(".github/workflows/desktop-packages.yml", repoRoot);
const filtersPath = new URL(".github/ci-paths.yml", repoRoot);
const serverTsconfigPath = new URL("packages/server/tsconfig.server.json", repoRoot);
const desktopPackagePath = new URL("packages/desktop/package.json", repoRoot);

function loadWorkflowYaml(relativeWorkflowPath) {
  return JSON.parse(
    execFileSync(
      "ruby",
      [
        "-ryaml",
        "-rjson",
        "-e",
        "puts JSON.generate(YAML.safe_load_file(ARGV[0], aliases: true))",
        relativeWorkflowPath,
      ],
      { cwd: repoRoot, encoding: "utf8" },
    ),
  );
}

// `optional` marks the jobs behind no check the `main` ruleset requires. ci.yml's
// `required` job summarizes all the others.
const gatedCiJobs = new Map([
  ["quality", { name: "quality", contracts: ["format", "quality", "relay", "sdk", "nix_hash"] }],
  ["sdk-tests-windows", { name: "sdk-tests (windows-latest)", contract: "sdk", optional: true }],
  ["typecheck", { name: "typecheck", contract: "quality" }],
  ["website-tests", { name: "website-tests", contract: "website", optional: true }],
  ["server-tests-ubuntu", { name: "server-tests (ubuntu-latest)", contracts: ["server", "hub"] }],
  ["server-tests-windows", { name: "server-tests (windows-latest)", contracts: ["server", "hub"] }],
  [
    "server-integration-windows",
    { name: "server-integration (windows-latest)", contract: "server" },
  ],
  [
    "server-tests-macos",
    { name: "server-tests (macos-latest, file observation)", contract: "server", optional: true },
  ],
  ["desktop-tests-ubuntu", { name: "desktop-tests (ubuntu-latest)", contract: "desktop" }],
  ["desktop-tests-windows", { name: "desktop-tests (windows-latest)", contract: "desktop" }],
  ["app-tests", { name: "app-tests", contract: "app" }],
  ["web-bundle", { name: "web-bundle", contract: "browser", optional: true }],
  ["playwright-1", { name: "playwright (shard 1/8)", contract: "browser" }],
  ["playwright-2", { name: "playwright (shard 2/8)", contract: "browser" }],
  ["playwright-3", { name: "playwright (shard 3/8)", contract: "browser" }],
  ["playwright-4", { name: "playwright (shard 4/8)", contract: "browser" }],
  ["playwright-5", { name: "playwright (shard 5/8)", contract: "browser" }],
  ["playwright-6", { name: "playwright (shard 6/8)", contract: "browser" }],
  ["playwright-7", { name: "playwright (shard 7/8)", contract: "browser" }],
  ["playwright-8", { name: "playwright (shard 8/8)", contract: "browser" }],
  ["cli-tests-1", { name: "cli-tests (shard 1/3)", contract: "cli" }],
  ["cli-tests-2", { name: "cli-tests (shard 2/3)", contract: "cli" }],
  ["cli-tests-3", { name: "cli-tests (shard 3/3)", contract: "cli" }],
  ["rust", { name: "rust", contract: "rust", optional: true }],
]);

function jobBlocks(source) {
  const jobs = new Map();
  let currentJob;

  for (const line of (source.split("\njobs:\n")[1] ?? source).split("\n")) {
    const jobMatch = /^  ([a-z0-9_-]+):\s*$/.exec(line);
    if (jobMatch) {
      currentJob = jobMatch[1];
      jobs.set(currentJob, []);
      continue;
    }
    if (currentJob) jobs.get(currentJob).push(line);
  }
  return jobs;
}

function loadFilters(path) {
  const filters = {};
  let currentFilter;

  for (const line of readFileSync(path, "utf8").split("\n")) {
    const filterMatch = /^([a-z_]+):\s*$/.exec(line);
    if (filterMatch) {
      currentFilter = filterMatch[1];
      filters[currentFilter] = [];
      continue;
    }
    const patternMatch = /^  - "([^"]+)"\s*$/.exec(line);
    if (currentFilter && patternMatch) filters[currentFilter].push(patternMatch[1]);
  }
  return filters;
}

function filesUnder(relativeDirectory, predicate) {
  const directory = new URL(`${relativeDirectory}/`, repoRoot);
  return readdirSync(directory, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) =>
      [relativeDirectory, relativePath(directory.pathname, entry.parentPath), entry.name]
        .filter(Boolean)
        .join("/")
        .replaceAll("\\", "/"),
    )
    .filter(predicate)
    .sort();
}

// Evaluates a workflow's own cancel-in-progress expression for a given trigger.
function cancelsInProgress(workflowPath, { ref, event = "push", inputs = {} }) {
  const source = readFileSync(workflowPath, "utf8");
  const expression = /^concurrency:\n  group: .+\n  cancel-in-progress: \$\{\{ (.+) \}\}$/m.exec(
    source,
  );
  assert.ok(expression, `${workflowPath.pathname} decides cancellation per run`);
  return runInNewContext(expression[1], {
    github: { ref, event_name: event },
    inputs,
    startsWith: (value, prefix) => value.startsWith(prefix),
  });
}

test("gated checks are statically named jobs with real job-level gating", () => {
  const workflowSource = readFileSync(ciWorkflowPath, "utf8");
  const jobs = jobBlocks(workflowSource);
  const trigger = workflowSource.split("jobs:", 1)[0];

  assert.match(trigger, /^\s+merge_group:\s*$/m);
  assert.doesNotMatch(workflowSource, /strategy:\s*\n\s+matrix:/);
  assert.doesNotMatch(workflowSource, /RUN_TESTS|Skip unaffected|No .* changes detected/);

  for (const [jobId, expected] of gatedCiJobs) {
    const job = jobs.get(jobId)?.join("\n");
    assert.ok(job, `missing static job ${jobId}`);
    assert.match(job, new RegExp(`^    name: ${expected.name.replace(/[()]/g, "\\$&")}$`, "m"));
    assert.match(job, /needs\.changes\.outputs\.full != 'false'/);
    for (const contract of expected.contracts ?? [expected.contract]) {
      assert.match(job, new RegExp(`needs\\.changes\\.outputs\\.${contract} != 'false'`));
    }
  }
});

test("the required job covers the jobs behind every required check", () => {
  const { jobs } = loadWorkflowYaml(".github/workflows/ci.yml");
  const requiredJobs = [...gatedCiJobs.keys()].filter((jobId) => !gatedCiJobs.get(jobId).optional);

  assert.deepEqual(jobs.required.needs.toSorted(), requiredJobs.toSorted());
  assert.deepEqual(
    Object.keys(jobs).toSorted(),
    [...gatedCiJobs.keys(), "changes", "required"].toSorted(),
    "every new job declares whether it is optional",
  );
  assert.equal(jobs.required.if, "${{ always() }}");

  // A failed upstream job makes success() false. A required job that skips then
  // would pass `required` without running.
  for (const jobId of requiredJobs) {
    const condition = /^\$\{\{ (.*!cancelled\(\).*) \}\}$/.exec(jobs[jobId].if);
    assert.ok(condition, `${jobId} needs !cancelled() to override the default success() check`);
    const runs = runInNewContext(condition[1], {
      needs: { changes: { outputs: {} } },
      cancelled: () => false,
      success: () => false,
    });
    assert.equal(runs, true, `${jobId} must run after a failed upstream job`);
  }
});

test("the required job passes only when every need succeeded or was skipped", () => {
  const [step] = loadWorkflowYaml(".github/workflows/ci.yml").jobs.required.steps;
  assert.equal(step.env.NEEDS, "${{ toJSON(needs) }}");
  const passes = (...results) => {
    const needs = Object.fromEntries(results.map((result, index) => [`job-${index}`, { result }]));
    const env = { ...process.env, NEEDS: JSON.stringify(needs) };
    return spawnSync("bash", ["-e", "-c", step.run], { env }).status === 0;
  };

  assert.equal(passes("success", "skipped"), true);
  assert.equal(passes("skipped", "skipped"), true);
  assert.equal(passes("success", "failure"), false);
  assert.equal(passes("cancelled", "success"), false);
});

test("CI injects OpenRouter as its only provider inference secret", () => {
  const source = readFileSync(ciWorkflowPath, "utf8");
  const providerSecrets = new Set(
    [...source.matchAll(/secrets\.([A-Z0-9_]+)/g)]
      .map((match) => match[1])
      .filter((name) => /ANTHROPIC|CLAUDE|OPENAI|OPENROUTER|CODEX|GEMINI/.test(name)),
  );
  assert.deepEqual([...providerSecrets], ["OPENROUTER_API_KEY"]);
});

test("pull-request checks run for every base branch, including stacked PRs", () => {
  for (const workflowPath of [ciWorkflowPath, nixWorkflowPath, desktopPackagesWorkflowPath]) {
    const trigger = readFileSync(workflowPath, "utf8").split("jobs:", 1)[0];
    const pullRequest = trigger.match(/^  pull_request:\n((?:    .*\n)*)/m);
    assert.ok(pullRequest, `${workflowPath.pathname} runs on pull requests`);
    assert.doesNotMatch(pullRequest[1], /branches/);
  }
});

test("superseded CI and packaging runs cancel everywhere except main", () => {
  assert.match(
    readFileSync(ciWorkflowPath, "utf8"),
    /^concurrency:\n  group: ci-\$\{\{ github\.workflow \}\}-\$\{\{ github\.ref \}\}$/m,
    "CI groups runs by ref",
  );
  for (const workflowPath of [ciWorkflowPath, dockerWorkflowPath, desktopPackagesWorkflowPath]) {
    const cancels = (ref) => cancelsInProgress(workflowPath, { ref });
    // A run cancelled mid-flight leaves CANCELLED checks, which paint the main commit red.
    assert.equal(cancels("refs/heads/main"), false, workflowPath.pathname);
    assert.equal(cancels("refs/pull/1/merge"), true, workflowPath.pathname);
    assert.equal(cancels("refs/heads/release/1.0"), true, workflowPath.pathname);
  }
  for (const workflowPath of [ciWorkflowPath, dockerWorkflowPath, nixWorkflowPath]) {
    let source = readFileSync(workflowPath, "utf8");
    // ci.yml's `required` job must outlive cancellation to report it as a failure.
    if (workflowPath === ciWorkflowPath) source = source.replace("    if: ${{ always() }}\n", "");
    assert.doesNotMatch(
      source,
      /\$\{\{\s*always\(\)/,
      "always() keeps jobs alive after concurrency cancellation; use !cancelled() for fail-open gating",
    );
  }
});

test("published npm packages declare and ship the repository license", () => {
  const rootManifest = JSON.parse(readFileSync(new URL("package.json", repoRoot), "utf8"));
  assert.match(rootManifest.scripts["release:publish"], /scripts\/publish-release-packages\.mjs/);
  assert.match(rootManifest.scripts["release:ship"], /^npm run release:push$/);
  assert.match(rootManifest.scripts["release:ship:beta"], /^npm run release:push$/);
  const workspaceArgs = PUBLISH_WORKSPACES.map((workspace) => `--workspace=${workspace}`);
  const packOutput = JSON.parse(
    execFileSync("npm", ["pack", "--dry-run", "--ignore-scripts", "--json", ...workspaceArgs], {
      cwd: repoRoot,
      encoding: "utf8",
    }),
  );
  // npm 10 prints an array of packages; newer npm (12 here) an object keyed by package name.
  const packed = Array.isArray(packOutput) ? packOutput : Object.values(packOutput);
  const manifests = new Map(
    rootManifest.workspaces.map((workspace) => {
      const directory = new URL(`${workspace}/`, repoRoot);
      const manifest = JSON.parse(readFileSync(new URL("package.json", directory), "utf8"));
      return [manifest.name, { directory, manifest }];
    }),
  );
  // npm 12 keys the report by package name; older npm returns an array.
  const packs = Array.isArray(packed) ? packed : Object.values(packed);
  const licenses = packs.map(({ name, files }) => ({
    name,
    license: manifests.get(name).manifest.license,
    files: files.filter((file) => file.path === "LICENSE").map((file) => file.path),
  }));
  assert.deepEqual(
    licenses,
    PUBLISH_WORKSPACES.map((workspace) => ({
      name: workspace,
      license: "Apache-2.0",
      files: ["LICENSE"],
    })),
  );
  const repositoryLicense = readFileSync(new URL("LICENSE", repoRoot), "utf8");
  for (const { name } of packs) {
    const { directory } = manifests.get(name);
    assert.equal(readFileSync(new URL("LICENSE", directory), "utf8"), repositoryLicense, name);
  }
});

test("focused contracts stay inside existing required checks", () => {
  const jobs = jobBlocks(readFileSync(ciWorkflowPath, "utf8"));
  const changes = jobs.get("changes")?.join("\n") ?? "";
  const server = jobs.get("server-tests-ubuntu")?.join("\n") ?? "";
  const desktop = jobs.get("desktop-tests-ubuntu")?.join("\n") ?? "";

  assert.match(changes, /scripts\/daemon-launch-contract\.test\.mjs/);
  assert.doesNotMatch(changes, /Install dependencies|npm run build/);

  assert.match(server, /test:hub-cli-contract/);
  assert.match(server, /npm run test --workspace=@getpaseo\/server/);
  assert.ok(!jobs.has("hub-cli-contract"));

  assert.match(desktop, /PASEO_WEB_PLATFORM=electron npx expo export --platform web/);
  assert.match(desktop, /E2E_WEB_DIST_DIR: packages\/app\/dist/);
  assert.match(desktop, /test:e2e:renderer/);
  assert.match(desktop, /test:e2e:browser-tabs/);
  assert.match(desktop, /npm run test --workspace=@getpaseo\/desktop/);
  assert.ok(!jobs.has("desktop-browser-bridge"));
  assert.ok(!jobs.has("playwright-desktop"));
});

test("ordinary CI keeps app tests without prebuilding Android modules", () => {
  const source = readFileSync(ciWorkflowPath, "utf8");
  const app = jobBlocks(source).get("app-tests").join("\n");
  assert.match(app, /npm run build:app-deps/);
  assert.match(app, /npm run test --workspace=@getpaseo\/app/);
  assert.doesNotMatch(source, /test:android|expo prebuild|gradlew|actions\/setup-java/);
});

test("server builds exclude test utilities at every domain depth", () => {
  const tsconfig = JSON.parse(readFileSync(serverTsconfigPath, "utf8"));
  assert.ok(tsconfig.exclude.includes("src/server/**/test-utils/**"));
  assert.ok(!tsconfig.exclude.includes("src/server/test-utils/**"));
});

test("PR routing declares stable behavior ownership", () => {
  const filters = loadFilters(filtersPath);
  assert.deepEqual(filters, {
    routing: [".github/ci-paths.yml"],
    workspace: [
      ".mise.toml",
      ".tool-versions",
      "package.json",
      "package-lock.json",
      "patches/**",
      "scripts/**",
      "tsconfig.json",
      "tsconfig.base.json",
      "vitest.config.ts",
    ],
    ci: [".github/actions/**", ".github/workflows/ci.yml"],
    format: [
      ".agents/**/*.{cjs,css,html,js,json,jsonc,jsx,md,mjs,ts,tsx,yaml,yml}",
      ".github/**/*.{cjs,css,html,js,json,jsonc,jsx,md,mjs,ts,tsx,yaml,yml}",
      "**/*.{cjs,css,html,js,json,jsonc,jsx,md,mjs,ts,tsx,yaml,yml}",
      "packages/expo-two-way-audio/**",
    ],
    quality: ["**/*.{cjs,js,json,jsx,mjs,ts,tsx}", "packages/expo-two-way-audio/**"],
    hub: ["packages/cli/src/commands/hub/**", "packages/server/src/server/hub/**"],
    server: ["plugins/**", "packages/server/**", "packages/app/e2e/support/fixtures/recording.*"],
    desktop: [
      "packages/desktop/**",
      "packages/app/src/desktop/**",
      "packages/app/src/**/*.electron.{ts,tsx}",
      "packages/server/src/server/browser-tools/**",
      "packages/app/e2e/support/**",
      "packages/app/*config.{cjs,js,ts}",
      "packages/app/package.json",
    ],
    app: [
      "packages/app/**",
      "packages/expo-two-way-audio/**",
      "packages/react-native-enriched-markdown/**",
    ],
    sdk: [
      "packages/plugin/**",
      "plugin-examples/**",
      "public-docs/plugins/**",
      "skills/paseo-plugin/**",
      "packages/client/**",
      "packages/highlight/**",
      "packages/protocol/**",
      "packages/workflows/**",
    ],
    nix_hash: [
      "package-lock.json",
      "nix/**",
      "flake.lock",
      "scripts/fix-lockfile.mjs",
      "scripts/update-nix.sh",
    ],
    browser: [
      "packages/server/src/server/agent/provider-snapshot-manager.ts",
      "packages/server/src/server/session/provider/provider-catalog-session.ts",
      "packages/client/src/compat/normalize-provider-models.ts",
      "packages/protocol/src/client-capabilities.ts",
      "packages/server/src/server/agent/provider-registry.ts",
      "packages/server/src/server/agent/agent-sdk-types.ts",
      "packages/server/src/server/agent/providers/codex-app-server-agent.ts",
      "packages/server/src/server/agent/providers/claude/agent.ts",
      "packages/server/src/server/agent/plugin-provider.ts",
      "packages/server/src/server/plugins/{index,managed-source,plugin-process,plugin-process-protocol,runtime}.ts",
      "packages/server/src/executable-resolution/**",
      "packages/plugin/src/server/provider.ts",
      "packages/app/src/!(desktop)/**",
      "packages/app/e2e/browser/**",
      "packages/app/e2e/support/**",
      "packages/app/assets/**",
      "packages/app/public/**",
      "packages/app/index.ts",
      "packages/app/*config.{cjs,js,ts}",
      "packages/app/package.json",
      "packages/react-native-enriched-markdown/**",
    ],
    relay: ["packages/relay/**"],
    website: [
      "packages/website/**",
      "packages/protocol/**",
      "public-docs/**",
      "CHANGELOG.md",
      "CHANGELOG.zh-CN.md",
      "README*.md",
      "assets/brand/**",
      "packages/app/assets/images/editor-apps/finder.png",
    ],
    cli: ["packages/cli/**", "packages/server/**", "packages/plugin/**", "plugins/**"],
    rust: [
      "rust/**",
      "packages/server/src/server/agent/providers/claude/**",
      "packages/server/src/server/agent/providers/codex*",
      "packages/server/src/server/agent/providers/codex/**",
      "scripts/ci/provider-parity.sh",
    ],
  });
});

test("cross-package invariants live in the suite that owns them", () => {
  const cliTests = filesUnder("packages/cli", (path) => path.endsWith(".test.ts"));
  assert.ok(cliTests.length > 0);
  for (const path of cliTests) {
    assert.doesNotMatch(
      readFileSync(new URL(path, repoRoot), "utf8"),
      /server\/src\/server\/test-utils/,
      path,
    );
  }

  const protocolWireCompatibility = new URL(
    "packages/protocol/src/messages.wire-compat.test.ts",
    repoRoot,
  );
  assert.match(readFileSync(protocolWireCompatibility, "utf8"), /wire schema compatibility/);
});

test("browser and desktop tests have exclusive, directory-owned suites", () => {
  const filters = loadFilters(filtersPath);
  const browserSpecs = filesUnder("packages/app/e2e", (path) => path.endsWith(".spec.ts"));
  const desktopSpecs = filesUnder("packages/desktop/e2e", (path) => path.endsWith(".spec.ts"));

  assert.ok(browserSpecs.length > 0);
  assert.ok(desktopSpecs.length > 0);
  assert.ok(browserSpecs.every((path) => path.startsWith("packages/app/e2e/browser/")));
  assert.ok(desktopSpecs.every((path) => path.startsWith("packages/desktop/e2e/")));

  const desktopPackage = JSON.parse(readFileSync(desktopPackagePath, "utf8"));
  assert.match(desktopPackage.scripts.test, /--exclude ["']e2e\/\*\*["']/);

  for (const path of browserSpecs) {
    assert.doesNotMatch(
      readFileSync(new URL(path, repoRoot), "utf8"),
      /paseoDesktop|injectDesktopBridge/,
    );
  }
  for (const path of desktopSpecs) {
    assert.ok(path.startsWith("packages/desktop/e2e/"));
  }

  const routingSource = readFileSync(filtersPath, "utf8");
  assert.doesNotMatch(routingSource, /desktop_bridge|playwright_desktop|browser-\*|browser-\*\//);
  assert.deepEqual(filters.desktop, [
    "packages/desktop/**",
    "packages/app/src/desktop/**",
    "packages/app/src/**/*.electron.{ts,tsx}",
    "packages/server/src/server/browser-tools/**",
    "packages/app/e2e/support/**",
    "packages/app/*config.{cjs,js,ts}",
    "packages/app/package.json",
  ]);
  assert.deepEqual(filters.browser, [
    "packages/server/src/server/agent/provider-snapshot-manager.ts",
    "packages/server/src/server/session/provider/provider-catalog-session.ts",
    "packages/client/src/compat/normalize-provider-models.ts",
    "packages/protocol/src/client-capabilities.ts",
    "packages/server/src/server/agent/provider-registry.ts",
    "packages/server/src/server/agent/agent-sdk-types.ts",
    "packages/server/src/server/agent/providers/codex-app-server-agent.ts",
    "packages/server/src/server/agent/providers/claude/agent.ts",
    "packages/server/src/server/agent/plugin-provider.ts",
    "packages/server/src/server/plugins/{index,managed-source,plugin-process,plugin-process-protocol,runtime}.ts",
    "packages/server/src/executable-resolution/**",
    "packages/plugin/src/server/provider.ts",
    "packages/app/src/!(desktop)/**",
    "packages/app/e2e/browser/**",
    "packages/app/e2e/support/**",
    "packages/app/assets/**",
    "packages/app/public/**",
    "packages/app/index.ts",
    "packages/app/*config.{cjs,js,ts}",
    "packages/app/package.json",
    "packages/react-native-enriched-markdown/**",
  ]);
});

test("Docker image installs the daemon closure traced from the lockfile tree", () => {
  const dockerfile = readFileSync(dockerfilePath, "utf8").replace(/\\\n/g, " ");
  const stages = dockerfile.split(/^FROM /m).slice(1);
  const finalStage = stages.at(-1);

  assert.doesNotMatch(dockerfile, /npm install\b/, "no install resolves dependencies afresh");
  assert.doesNotMatch(dockerfile, /npm pack\b|paseo-packs/, "no workspace tarballs");
  assert.match(dockerfile, /^RUN .*\bnpm ci\b/m, "dependencies come from package-lock.json");
  assert.match(
    dockerfile,
    /scripts\/trace-daemon\.mjs/,
    "the closure is traced like the Nix package",
  );
  const closureStage = stages.find((stage) => /\bAS closure\b/.test(stage.split("\n", 1)[0]));
  assert.ok(closureStage, "a closure stage assembles the runtime tree");
  assert.doesNotMatch(
    closureStage.split("\n", 1)[0],
    /--platform=\$BUILDPLATFORM/,
    "native packages resolve for the target architecture",
  );
  assert.doesNotMatch(finalStage, /\bnpm\b/, "the final stage never talks to the npm registry");
  assert.match(finalStage, /COPY --from=\S+ \/opt\/paseo \/opt\/paseo/);
  assert.match(finalStage, /\/usr\/local\/bin\/paseo\b/, "paseo is on PATH");
});

test("Docker checks build every published platform on a native runner without publishing", () => {
  const source = readFileSync(dockerWorkflowPath, "utf8");
  const jobs = jobBlocks(source);
  const build = jobs.get("build").join("\n");
  const publish = jobs.get("publish").join("\n");
  const platforms = /^  PLATFORMS: (.+)$/m.exec(source)[1].split(",");
  const targets = [...build.matchAll(/- platform: (\S+)\s+runner: (\S+)/g)];
  assert.deepEqual(
    targets.map(([, platform]) => platform),
    platforms,
  );
  for (const [, platform, runner] of targets) {
    assert.equal(runner.endsWith("-arm"), platform === "linux/arm64");
  }
  assert.match(build, /runs-on: \$\{\{ matrix.runner \}\}/);
  assert.match(build, /platforms: \$\{\{ matrix.platform \}\}/);
  assert.match(build, /fail-fast: false/);
  assert.match(build, /push: false/);
  assert.doesNotMatch(build, /setup-qemu|packages: write|push: true/);
  assert.match(publish, /platforms: \$\{\{ env.PLATFORMS \}\}/);
  assert.match(publish, /push: true/);
});

test("Docker packaging runs on main while Nix verifies packaging PRs on Linux", () => {
  const docker = readFileSync(dockerWorkflowPath, "utf8");
  const dockerTrigger = docker.split("jobs:", 1)[0];
  assert.match(dockerTrigger, /push:\s*\n\s+branches: \[main\]/);
  assert.doesNotMatch(dockerTrigger, /pull_request/);
  assert.doesNotMatch(docker, /dorny\/paths-filter/);
  assert.match(
    docker,
    /group: docker-\$\{\{ github\.workflow \}\}-\$\{\{ github\.event_name == 'workflow_dispatch' && inputs\.publish == 'true' && format\('publish-\{0\}', inputs\.paseo_version \|\| github\.run_id\) \|\| github\.ref \}\}/,
    "manual Docker release retries use their own concurrency group so main pushes never cancel them",
  );
  assert.equal(
    cancelsInProgress(dockerWorkflowPath, { ref: "refs/tags/v1.0.0" }),
    false,
    "tag publishes finish",
  );
  const dispatch = (publish) =>
    cancelsInProgress(dockerWorkflowPath, {
      ref: "refs/heads/release/1.0",
      event: "workflow_dispatch",
      inputs: { publish },
    });
  assert.equal(dispatch("true"), false, "manual publishes finish");
  assert.equal(dispatch("false"), true, "a newer manual check supersedes the running one");

  const nix = readFileSync(nixWorkflowPath, "utf8");
  const nixTrigger = nix.split("jobs:", 1)[0];
  assert.match(nixTrigger, /push:\s*\n\s+branches: \[main\]/);
  assert.match(nixTrigger, /^\s+workflow_dispatch:/m);
  assert.match(nixTrigger, /pull_request:\s*\n\s+paths:/);
  for (const expectedPath of [
    "nix/**",
    "package.json",
    "package-lock.json",
    "patches/**",
    "packages/server/**",
    "packages/cli/**",
    "packages/desktop/**",
    "scripts/postinstall-patches.mjs",
    "scripts/trace-daemon.mjs",
    "scripts/is-main-module.mjs",
    ".github/workflows/nix.yml",
  ]) {
    assert.match(
      nixTrigger,
      new RegExp(`- "${expectedPath.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}"`),
      `Nix PR paths include ${expectedPath}`,
    );
  }
  assert.match(nixTrigger, /cancel-in-progress: \$\{\{ github\.event_name == 'pull_request' \}\}/);
  assert.doesNotMatch(nix, /dorny\/paths-filter/);
  assert.match(
    jobBlocks(nix).get("build-desktop-darwin").join("\n"),
    /^    if: \$\{\{ github\.event_name != 'pull_request' \}\}$/m,
    "Nix PR checks run the Linux build and daemon smoke without allocating macOS runners",
  );
});

test("CI and desktop packaging verify release branches isolated from main traffic", () => {
  const ciTrigger = readFileSync(ciWorkflowPath, "utf8").split("jobs:", 1)[0];
  assert.match(ciTrigger, /push:\s*\n\s+branches: \[main, "release\/\*\*"\]/);

  const source = readFileSync(desktopPackagesWorkflowPath, "utf8");
  const trigger = source.split("jobs:", 1)[0];
  assert.match(trigger, /push:\s*\n\s+branches: \[main, "release\/\*\*"\]/);
  assert.match(trigger, /^\s+workflow_dispatch:/m);
  assert.match(trigger, /pull_request:\s*\n\s+paths:/);
  assert.match(trigger, /- "packages\/desktop\/\*\*"/);
  assert.doesNotMatch(source, /dorny\/paths-filter/);
  for (const action of ["actions/checkout", "actions/setup-node", "actions/upload-artifact"]) {
    assert.match(source, new RegExp(`${action}@[0-9a-f]{40} # v\\d+\\.\\d+\\.\\d+`));
  }
});

test("stable iOS releases upload once and distribute to external testers before App Store review", () => {
  const source = readFileSync(
    new URL("packages/app/.eas/workflows/release-mobile.yml", repoRoot),
    "utf8",
  );
  const jobs = jobBlocks(source);
  const uploads = [...jobs.entries()].filter(
    ([, lines]) =>
      lines.some((line) => /^    type: (submit|testflight)$/.test(line)) &&
      lines.some((line) => line.includes("needs.build_ios.outputs.build_id")),
  );
  assert.equal(uploads.length, 1, "the iOS binary must be uploaded exactly once");
  const [distributionId, distributionLines] = uploads[0];
  const distribution = distributionLines.join("\n");
  assert.match(distribution, /^    type: testflight$/m);
  assert.match(distribution, /external_groups:\s*\n\s+- Paseo Beta/);
  assert.match(distribution, /^      submit_beta_review: true$/m);
  assert.match(distribution, /^      wait_processing_timeout_seconds: 3600$/m);

  const review = jobs.get("submit_ios_for_review").join("\n");
  assert.match(review, new RegExp(`needs: \\[build_ios, ${distributionId}\\]`));
  assert.match(review, /APP_VERSION="\$\{\{ needs\.build_ios\.outputs\.app_version \}\}"/);
  assert.match(
    review,
    /APP_BUILD_VERSION="\$\{\{ needs\.build_ios\.outputs\.app_build_version \}\}"/,
  );
  assert.match(review, /REPLACE_IN_REVIEW="false"/);
  assert.match(review, /bundle exec fastlane ios submit_review/);
});

test("iOS App Store review queue EAS workflows and Fastlane lanes stay wired and tested", (t) => {
  const resubmit = readFileSync(
    new URL("packages/app/.eas/workflows/resubmit-ios-review.yml", repoRoot),
    "utf8",
  );
  assert.match(
    resubmit,
    /replace_in_review:\s*\n\s+type: boolean\s*\n\s+required: false\s*\n\s+default: false/,
  );
  assert.match(resubmit, /export REPLACE_IN_REVIEW="\$\{\{ inputs\.replace_in_review \}\}"/);
  assert.match(resubmit, /bundle exec fastlane ios submit_review/);

  const status = readFileSync(
    new URL("packages/app/.eas/workflows/ios-review-status.yml", repoRoot),
    "utf8",
  );
  assert.match(status, /^  workflow_dispatch: \{\}$/m);
  assert.match(status, /bundle exec fastlane ios review_status/);

  const cancel = readFileSync(
    new URL("packages/app/.eas/workflows/cancel-ios-review.yml", repoRoot),
    "utf8",
  );
  assert.match(cancel, /expected_version:\s*\n\s+type: string\s*\n\s+required: false/);
  assert.match(cancel, /export EXPECTED_VERSION="\$\{\{ inputs\.expected_version \}\}"/);
  assert.match(cancel, /bundle exec fastlane ios cancel_review/);

  if (!hasRuby) {
    t.skip("ruby is not installed");
    return;
  }
  // Validate all EAS workflow YAML files with Ruby's built-in Psych YAML parser,
  // check Ruby syntax on Fastlane files, and run the Ruby unit test suite.
  for (const easWorkflowPath of [
    "packages/app/.eas/workflows/release-mobile.yml",
    "packages/app/.eas/workflows/nightly-ios.yml",
    "packages/app/.eas/workflows/resubmit-ios-review.yml",
    "packages/app/.eas/workflows/ios-review-status.yml",
    "packages/app/.eas/workflows/cancel-ios-review.yml",
  ]) {
    const parsed = loadWorkflowYaml(easWorkflowPath);
    assert.ok(
      parsed && typeof parsed === "object" && parsed.jobs && typeof parsed.jobs === "object",
      `Invalid YAML: ${easWorkflowPath}`,
    );
  }

  for (const rubyFile of [
    "packages/app/fastlane/Fastfile",
    "packages/app/fastlane/ios_review.rb",
    "packages/app/fastlane/ios_review_test.rb",
  ]) {
    const syntax = spawnSync("ruby", ["-c", rubyFile], { cwd: repoRoot, encoding: "utf8" });
    assert.equal(syntax.status, 0, syntax.stderr || syntax.stdout);
  }

  const unitTests = spawnSync("ruby", ["packages/app/fastlane/ios_review_test.rb"], {
    cwd: repoRoot,
    encoding: "utf8",
  });
  assert.equal(unitTests.status, 0, `${unitTests.stdout}\n${unitTests.stderr}`);
});

test("website tests run in their own website-gated job without blocking typecheck", () => {
  const jobs = jobBlocks(readFileSync(ciWorkflowPath, "utf8"));
  const typecheck = jobs.get("typecheck").join("\n");
  const website = jobs.get("website-tests").join("\n");

  assert.match(typecheck, /^    runs-on: ubuntu-latest$/m);
  assert.doesNotMatch(typecheck, /playwright|website-browser-debs|packages\/website/);

  assert.match(website, /^    runs-on: ubuntu-24\.04$/m);
  assert.match(website, /run: npm run build:protocol$/m);
  assert.match(website, /run: npx vitest run packages\/website\/src --bail=1$/m);
  assert.match(website, /run: npx playwright install chromium$/m);
  assert.match(website, /run: npm run test:e2e --workspace=@getpaseo\/website$/m);
  assert.match(website, /name: website-playwright-results/);
});

test("eight Playwright shards share three-worker coverage", () => {
  const source = readFileSync(ciWorkflowPath, "utf8");
  const jobs = jobBlocks(source);
  const webBundle = jobs.get("web-bundle")?.join("\n") ?? "";
  assert.match(webBundle, /^    needs: changes$/m);
  assert.match(
    webBundle,
    /cd packages\/app && PASEO_WEB_PROFILING=1 npx expo export --platform web/,
  );
  assert.match(webBundle, /name: e2e-build-outputs/);
  for (let shard = 1; shard <= 8; shard++) {
    const job = jobs.get(`playwright-${shard}`).join("\n");
    assert.match(job, /^    needs: \[changes, web-bundle\]$/m);
    assert.doesNotMatch(
      job,
      /needs\.web-bundle\.result == 'success'/,
      "required Playwright checks must fail rather than skip when web-bundle fails",
    );
    assert.match(job, new RegExp(`PLAYWRIGHT_SHARD: "${shard}/8"`));
    assert.match(job, new RegExp(`PLAYWRIGHT_ARTIFACT: "${shard}"`));
    assert.match(
      job,
      shard === 1 ? /steps: &playwright_test_steps/ : /steps: \*playwright_test_steps/,
    );
  }
  const shared = jobs.get("playwright-1").join("\n");
  assert.match(shared, /if: \$\{\{ needs\.web-bundle\.result != 'success' \}\}/);
  assert.match(shared, /E2E_WORKERS: "3"/);
  assert.match(shared, /E2E_WEB_DIST_DIR: packages\/app\/dist/);
  const weights = /PWTEST_SHARD_WEIGHTS: "([\d:]+)"/.exec(shared)[1].split(":").map(Number);
  assert.equal(weights.length, 8);
  assert.ok(weights.every((weight) => weight > 0));
  assert.match(shared, /npm run test:e2e --workspace=@getpaseo\/app -- --shard=/);

  // No Playwright-only result job. The ruleset names the shards directly; `required`
  // covers them but is not required. A fan-in job needs its own runner, and under
  // contention one queued 8m08s behind the last shard.
  assert.equal(jobs.has("playwright"), false);
});

test("quality preserves commands and routes each domain independently after failures", () => {
  const jobs = jobBlocks(readFileSync(ciWorkflowPath, "utf8"));
  const quality = jobs.get("quality").join("\n");
  assert.doesNotMatch(quality, /^\s+continue-on-error:/m);
  const commands = {
    format: ["npm run format:check"],
    quality: [
      "npm exec --no -- lockfile-lint --path package-lock.json --type npm --allowed-hosts npm --allowed-urls https://github.com/getpaseo/zod-aot/releases/download/v0.21.9-paseo.1/zod-aot-0.21.9-paseo.1.tgz --validate-https --validate-integrity",
      "npm run lint",
      "node --test scripts/oxlint/paseo-plugin.test.mjs",
    ],
    relay: ["npm run build:relay", "npm run test --workspace=@getpaseo/relay"],
    sdk: [
      "npm run build:relay && npm run build:client",
      "npm run build:plugin",
      "npm run test --workspace=@getpaseo/plugin",
      "npm run test --workspace=@getpaseo/protocol",
      "npm run test --workspace=@getpaseo/client",
      "npm run test --workspace=@getpaseo/highlight",
      "npm run build:workflows",
      "npm run test --workspace=@getpaseo/workflows",
      "npm run typecheck:examples --workspace=@getpaseo/client",
    ],
    nix_hash: ["./scripts/update-nix.sh --check"],
  };
  const checks = [...quality.matchAll(/        if: \$\{\{ (.+) \}\}\n        run: (.+)/g)];
  assert.deepEqual(
    checks.map(([, , command]) => command),
    Object.values(commands).flat(),
  );
  const domains = Object.keys(commands);
  function accepts(expression, outputs, { cancelled = false, installed = true } = {}) {
    // Prior checks have failed: success() is false. Explicit !cancelled() must
    // override Actions' default success condition so later domains still run.
    assert.match(expression, /!cancelled\(\)/);
    return runInNewContext(expression, {
      needs: { changes: { outputs } },
      steps: { install: { outcome: installed ? "success" : "failure" } },
      cancelled: () => cancelled,
      success: () => false,
    });
  }
  const disabled = { full: "false", ...Object.fromEntries(domains.map((key) => [key, "false"])) };
  const jobCondition = /    if: \$\{\{ (.+) \}\}/.exec(quality)[1];
  assert.equal(accepts(jobCondition, disabled), false);
  for (const selected of domains) {
    const outputs = { ...disabled, [selected]: "true" };
    assert.equal(accepts(jobCondition, outputs), true);
    for (const [, expression, command] of checks) {
      assert.equal(accepts(expression, outputs), commands[selected].includes(command), command);
    }
  }
  for (const [, expression] of checks) {
    assert.equal(accepts(expression, { ...disabled, full: "true" }), true);
    assert.equal(accepts(expression, {}), true, "missing routing outputs fail open");
    assert.equal(accepts(expression, {}, { cancelled: true }), false);
    assert.equal(accepts(expression, {}, { installed: false }), false);
  }
  assert.equal(accepts(jobCondition, {}, { cancelled: true }), false);
});

test("plugin SDK tests run on real Windows", () => {
  const sdk = jobBlocks(readFileSync(ciWorkflowPath, "utf8")).get("sdk-tests-windows").join("\n");
  assert.match(sdk, /^    runs-on: windows-latest$/m);
  assert.match(sdk, /run: npm run test --workspace=@getpaseo\/plugin$/m);
  assert.doesNotMatch(sdk, /continue-on-error/);
});

test("Windows units and integration run independently with complete routed coverage", () => {
  const source = readFileSync(ciWorkflowPath, "utf8");
  const jobs = jobBlocks(source);
  const ubuntu = jobs.get("server-tests-ubuntu").join("\n");
  const windows = jobs.get("server-tests-windows").join("\n");
  const integration = jobs.get("server-integration-windows").join("\n");
  assert.match(ubuntu, /run: npm run test --workspace=@getpaseo\/server/);
  assert.match(windows, /run: npm run test:unit --workspace=@getpaseo\/server -- --shard=2\/2/);
  assert.doesNotMatch(windows, /run: npm run test(?: |:integration)/);
  assert.match(
    integration,
    /run: npm run test:unit --workspace=@getpaseo\/server -- --shard=1\/2$/m,
  );
  assert.doesNotMatch(integration, /server_plugin_tests|server_hub_contract/);
  for (const job of [windows, integration]) {
    assert.match(job, /^    needs: changes$/m, "both phases become eligible independently");
    assert.match(job, /^    runs-on: windows-latest$/m);
    assert.doesNotMatch(job, /continue-on-error|maxWorkers/);
    for (const step of [
      "server_capacity",
      "server_checkout",
      "server_node",
      "server_fetch",
      "server_install",
      "server_agent_clis",
      "server_build",
    ]) {
      assert.match(ubuntu, new RegExp(`&${step}\\b`));
      assert.match(job, new RegExp(`- \\*${step}\\b`));
    }
    assert.match(job, /env: \*server_test_env/);
  }
  assert.doesNotMatch(windows, /--exclude/);
  assert.match(windows, /- \*server_plugin_tests/);
  assert.match(windows, /- \*server_hub_contract/);
  assert.match(ubuntu, /run: npm run test --workspace=@getpaseo\/builtin-plugins/);
  assert.match(ubuntu, /run: npm run test:hub-cli-contract --workspace=@getpaseo\/server/);

  const scripts = JSON.parse(
    readFileSync(new URL("packages/server/package.json", repoRoot), "utf8"),
  ).scripts;
  assert.equal(scripts.test, "npm run test:unit && npm run test:integration");
  assert.equal(scripts["test:unit"], 'vitest run --fileParallelism --exclude "**/*.e2e.test.ts"');
  assert.equal(
    scripts["test:integration"],
    "npm run test:integration:files && npm run test:integration:named",
  );
  const files = scripts["test:integration:files"];
  assert.match(files, /^vitest run --fileParallelism [^&]+$/);
  assert.doesNotMatch(files, / -t /);
  // Each vitest start costs about half a minute on Windows, so the
  // name-filtered files share one invocation and one combined filter.
  assert.equal(
    scripts["test:integration:named"],
    'vitest run --fileParallelism src/server/agent/providers/omp/history.e2e.test.ts src/server/daemon-e2e/git-operations.e2e.test.ts src/server/session.create-agent-worktree-autoarchive.e2e.test.ts src/server/agent/providers/opencode-bridge.local.e2e.test.ts src/server/daemon-e2e/relay-transport.e2e.test.ts src/server/agent/agent-mcp.e2e.test.ts src/server/plugins/agent-tools.e2e.test.ts -t "agent MCP protocol negotiation|merges into|creates a worktree and auto-archives both|versioned runtime|oversized attachments|connected hosts|password-protected daemon refuses|replays selected OMP history|changes the launch wrap|negotiates protected endpoint security"',
  );
  // Windows runs the file list minus explicit exclusions, so a new file runs there too.
  const windowsSteps = loadWorkflowYaml(".github/workflows/ci.yml").jobs[
    "server-integration-windows"
  ].steps;
  const windowsRun = windowsSteps.find((step) => step.name === "Run server integration tests").run;
  // Of the name-filtered tests, Windows runs the Git worktree merges and the OpenCode binaries.
  assert.equal(
    scripts["test:integration:named:windows"],
    'vitest run --fileParallelism src/server/daemon-e2e/git-operations.e2e.test.ts src/server/agent/providers/opencode-bridge.local.e2e.test.ts -t "merges into|versioned runtime"',
  );
  assert.deepEqual(
    windowsSteps.map((step) => step.run).filter((run) => run?.includes("test:integration")),
    [windowsRun, "npm run test:integration:named:windows --workspace=@getpaseo/server"],
  );
  const [windowsCommand, ...exclusions] = windowsRun.split(" --exclude ");
  assert.equal(windowsCommand, "npm run test:integration:files --workspace=@getpaseo/server --");
  assert.ok(exclusions.length > 0);
  const listed = new Set(files.split(" ").filter((arg) => arg.endsWith(".test.ts")));
  for (const exclusion of exclusions) {
    assert.match(exclusion, /^"[^"*]+"$/, "exclude one file by its path, not a pattern");
    assert.ok(listed.has(exclusion.slice(1, -1)), `${exclusion} is not an integration file`);
  }
  const serverConfig = readFileSync(new URL("packages/server/vitest.config.ts", repoRoot), "utf8");
  assert.doesNotMatch(serverConfig, /maxWorkers:\s*1\b/);

  function condition(job) {
    return /    if: \$\{\{ (.+) \}\}/.exec(job)[1];
  }
  function selected(expression, outputs, cancelled = false) {
    return runInNewContext(expression, {
      needs: { changes: { outputs } },
      cancelled: () => cancelled,
    });
  }
  const unitCondition = condition(windows);
  const integrationCondition = condition(integration);
  const unitStep =
    /      - name: Run server unit tests \(shard 2\/2\)\n        if: \$\{\{ (.+) \}\}/.exec(
      windows,
    )[1];
  const hubStep =
    /      - &server_hub_contract\n        name: Run Hub CLI\/daemon contract\n        if: \$\{\{ (.+) \}\}/.exec(
      ubuntu,
    )[1];
  const pluginStep =
    /      - &server_plugin_tests\n        name: Run built-in plugin tests\n        if: \$\{\{ (.+) \}\}/.exec(
      ubuntu,
    )[1];
  for (const [outputs, units, integrations, hub] of [
    [{ full: "true", server: "false", hub: "false" }, true, true, false],
    [{ full: "false", server: "true", hub: "false" }, true, true, false],
    [{ full: "false", server: "false", hub: "true" }, true, false, true],
    [{ full: "false", server: "false", hub: "false" }, false, false, false],
    [{}, true, true, false],
  ]) {
    assert.equal(selected(unitCondition, outputs), units);
    assert.equal(selected(integrationCondition, outputs), integrations);
    assert.equal(selected(unitStep, outputs), integrations);
    assert.equal(selected(pluginStep, outputs), integrations);
    assert.equal(selected(hubStep, outputs), hub);
    assert.equal(selected(unitCondition, outputs, true), false);
    assert.equal(selected(integrationCondition, outputs, true), false);
  }
});

test("desktop release creates release-manifests before entering it and uses the xcrun retry script", () => {
  const workflow = readFileSync(new URL(".github/workflows/desktop-release.yml", repoRoot), "utf8");
  assert.match(workflow, /scripts\/macos-xcrun-retry\.sh/);
  assert.match(workflow, /mkdir -p release-manifests\s*\n\s+cd release-manifests/);
});

test("desktop release stamps an 18-hour rollout on a tag push and by default on a manual run", () => {
  const workflow = readFileSync(new URL(".github/workflows/desktop-release.yml", repoRoot), "utf8");
  const manualRunDefault = /\n {6}rollout_hours:\n(?: {8}.*\n)*? {8}default: "(\d+)"/.exec(
    workflow,
  );
  const tagPushDefault =
    /\n {2}ROLLOUT_HOURS: \$\{\{.*inputs\.rollout_hours \|\| '(\d+)' \}\}/.exec(workflow);

  assert.equal(manualRunDefault?.[1], "18");
  assert.equal(tagPushDefault?.[1], "18");
});

test("macOS release xcrun wrapper retries transient stapling and notarization failures without rebuilding", async (t) => {
  const wrapperSource = readFileSync(new URL("scripts/macos-xcrun-retry.sh", repoRoot), "utf8");
  const networkLostError =
    'Error Domain=NSURLErrorDomain Code=-1005 "The network connection was lost."';
  const notaryTimeoutWithId =
    'Error: HTTPError(statusCode: nil, error: Error Domain=NSURLErrorDomain Code=-1001 "The request timed out." UserInfo={NSErrorFailingURLStringKey=https://appstoreconnect.apple.com/notary/v2/submissions/ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba?})';
  const notaryOfflineWithId =
    'Error: HTTPError(statusCode: nil, error: Error Domain=NSURLErrorDomain Code=-1009 "The Internet connection appears to be offline." UserInfo={NSErrorFailingURLStringKey=https://appstoreconnect.apple.com/notary/v2/submissions/ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba?})';
  const notaryUploadTimeout =
    'Error: HTTPError(statusCode: nil, error: Error Domain=NSURLErrorDomain Code=-1001 "The request timed out.")';
  const acceptedJson = JSON.stringify({
    id: "ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba",
    message: "Successfully received submission info",
    status: "Accepted",
  });
  const invalidJson = JSON.stringify({
    id: "ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba",
    message: "Submission invalid",
    status: "Invalid",
  });

  const cases = [
    {
      name: "stapler success",
      steps: [{ code: 0, output: "stapled" }],
      args: ["stapler", "staple", "-v", "Paseo signed.app"],
      expected: 0,
      expectedCalls: [["stapler", "staple", "-v", "Paseo signed.app"]],
      expectPattern: /stapled/,
    },
    {
      name: "stapler transient then success",
      steps: [
        { code: 68, output: networkLostError },
        { code: 0, output: "stapled" },
      ],
      args: ["stapler", "staple", "-v", "Paseo signed.app"],
      expected: 0,
      expectedCalls: [
        ["stapler", "staple", "-v", "Paseo signed.app"],
        ["stapler", "staple", "-v", "Paseo signed.app"],
      ],
      expectPattern: /stapled/,
    },
    {
      name: "stapler exhausted network retries",
      steps: [
        { code: 68, output: networkLostError },
        { code: 68, output: networkLostError },
        { code: 68, output: networkLostError },
        { code: 68, output: networkLostError },
      ],
      args: ["stapler", "staple", "-v", "Paseo signed.app"],
      expected: 68,
      expectedCalls: Array.from({ length: 4 }, () => [
        "stapler",
        "staple",
        "-v",
        "Paseo signed.app",
      ]),
      expectPattern: /network connection was lost/,
    },
    {
      name: "stapler non-network error is not retried",
      steps: [{ code: 68, output: "ticket not found" }],
      args: ["stapler", "staple", "-v", "Paseo signed.app"],
      expected: 68,
      expectedCalls: [["stapler", "staple", "-v", "Paseo signed.app"]],
      expectPattern: /ticket not found/,
    },
    {
      name: "notarytool switches to wait when polling fails after upload and emits clean JSON",
      steps: [
        { code: 1, output: notaryTimeoutWithId },
        { code: 1, output: notaryOfflineWithId },
        { code: 0, output: acceptedJson },
      ],
      args: [
        "notarytool",
        "submit",
        "/tmp/Paseo.zip",
        "--apple-id",
        "id",
        "--password",
        "pw",
        "--team-id",
        "team",
        "--wait",
        "--output-format",
        "json",
      ],
      expected: 0,
      expectedCalls: [
        [
          "notarytool",
          "submit",
          "/tmp/Paseo.zip",
          "--apple-id",
          "id",
          "--password",
          "pw",
          "--team-id",
          "team",
          "--wait",
          "--output-format",
          "json",
        ],
        [
          "notarytool",
          "wait",
          "ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba",
          "--apple-id",
          "id",
          "--password",
          "pw",
          "--team-id",
          "team",
          "--output-format",
          "json",
        ],
        [
          "notarytool",
          "wait",
          "ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba",
          "--apple-id",
          "id",
          "--password",
          "pw",
          "--team-id",
          "team",
          "--output-format",
          "json",
        ],
      ],
      expectCleanJson: true,
    },
    {
      name: "notarytool retries submit when upload fails before submission ID exists",
      steps: [
        { code: 1, output: notaryUploadTimeout },
        { code: 0, output: acceptedJson },
      ],
      args: [
        "notarytool",
        "submit",
        "/tmp/Paseo.zip",
        "--apple-id",
        "id",
        "--wait",
        "--output-format",
        "json",
      ],
      expected: 0,
      expectedCalls: [
        [
          "notarytool",
          "submit",
          "/tmp/Paseo.zip",
          "--apple-id",
          "id",
          "--wait",
          "--output-format",
          "json",
        ],
        [
          "notarytool",
          "submit",
          "/tmp/Paseo.zip",
          "--apple-id",
          "id",
          "--wait",
          "--output-format",
          "json",
        ],
      ],
      expectCleanJson: true,
    },
    {
      name: "notarytool deterministic Invalid rejection is never retried",
      steps: [{ code: 0, output: invalidJson }],
      args: [
        "notarytool",
        "submit",
        "/tmp/Paseo.zip",
        "--apple-id",
        "id",
        "--wait",
        "--output-format",
        "json",
      ],
      expected: 0,
      expectedCalls: [
        [
          "notarytool",
          "submit",
          "/tmp/Paseo.zip",
          "--apple-id",
          "id",
          "--wait",
          "--output-format",
          "json",
        ],
      ],
      expectCleanJson: true,
    },
    {
      name: "notarytool bad credentials error is never retried",
      steps: [{ code: 1, output: "Error: HTTP status code: 401. Invalid credentials." }],
      args: [
        "notarytool",
        "submit",
        "/tmp/Paseo.zip",
        "--apple-id",
        "id",
        "--wait",
        "--output-format",
        "json",
      ],
      expected: 1,
      expectedCalls: [
        [
          "notarytool",
          "submit",
          "/tmp/Paseo.zip",
          "--apple-id",
          "id",
          "--wait",
          "--output-format",
          "json",
        ],
      ],
      expectPattern: /Invalid credentials/,
    },
  ];
  for (const scenario of cases) {
    await t.test(scenario.name, () => {
      const directory = mkdtempSync(join(tmpdir(), "xcrun-retry-"));
      try {
        const statePath = join(directory, "state.json");
        const realXcrun = join(directory, "real-xcrun");
        const wrapperPath = join(directory, "xcrun");
        writeFileSync(wrapperPath, wrapperSource, { mode: 0o755 });
        writeFileSync(join(directory, "sleep"), "#!/bin/sh\nexit 0\n", { mode: 0o755 });
        writeFileSync(statePath, JSON.stringify({ steps: scenario.steps, calls: [] }));
        writeFileSync(
          realXcrun,
          `#!/usr/bin/env node
const fs = require("node:fs");
const state = JSON.parse(fs.readFileSync(process.env.XCRUN_STATE, "utf8"));
state.calls.push(process.argv.slice(2));
const next = state.steps.shift();
fs.writeFileSync(process.env.XCRUN_STATE, JSON.stringify(state));
if (!next) process.exit(99);
process.stdout.write(next.output + "\\n");
process.exit(next.code);
`,
          { mode: 0o755 },
        );
        const result = spawnSync("bash", [wrapperPath, ...scenario.args], {
          encoding: "utf8",
          env: {
            ...process.env,
            PASEO_REAL_XCRUN: realXcrun,
            XCRUN_STATE: statePath,
            PATH: `${directory}:${process.env.PATH}`,
          },
          timeout: 5000,
        });
        assert.equal(result.status, scenario.expected, result.stdout + result.stderr);
        const state = JSON.parse(readFileSync(statePath, "utf8"));
        assert.deepEqual(state.calls, scenario.expectedCalls);
        if (scenario.expectCleanJson) {
          // @electron/notarize merges stdout and stderr before calling JSON.parse.
          const parsed = JSON.parse((result.stdout + result.stderr).trim());
          assert.equal(parsed.id, "ee2872f3-65d9-49f7-b2b5-adcdfe2db6ba");
        }
        if (scenario.expectPattern) {
          assert.match(result.stdout + result.stderr, scenario.expectPattern);
        }
      } finally {
        rmSync(directory, { recursive: true, force: true });
      }
    });
  }
});

// GitHub retires macOS 14 on 2026-11-02; brownouts already reject these jobs.
test("workflows avoid retired macOS 14 runners", () => {
  for (const path of filesUnder(".github/workflows", (candidate) => /\.ya?ml$/.test(candidate))) {
    assert.doesNotMatch(
      readFileSync(new URL(path, repoRoot), "utf8"),
      /macos-14(?:-large|-xlarge)?\b/,
      path,
    );
  }
});

test("macOS jobs use latest runners while preserving release architectures", () => {
  for (const [workflow, jobId] of [
    [ciWorkflowPath, "server-tests-macos"],
    [nixWorkflowPath, "build-desktop-darwin"],
  ]) {
    assert.match(
      jobBlocks(readFileSync(workflow, "utf8")).get(jobId).join("\n"),
      /^    runs-on: macos-latest$/m,
    );
  }
  const release = readFileSync(new URL(".github/workflows/desktop-release.yml", repoRoot), "utf8");
  assert.match(release, /runner: macos-latest\n\s+electron_arch: arm64/);
  // GitHub has no standard macos-latest-intel alias; use the newest Intel image.
  assert.match(release, /runner: macos-26-intel\n\s+electron_arch: x64/);
});

test("Nix desktop packaging resolves the workspace-local builder", () => {
  const source = readFileSync(new URL("nix/desktop-package.nix", repoRoot), "utf8");
  const invocation = source.match(/^\s+([^\n]*electron-builder) \\\n/m)?.[1];
  assert.ok(invocation, "Nix invokes the desktop packaging tool");
  const directory = mkdtempSync(join(tmpdir(), "nix-builder-resolution-"));
  try {
    const desktop = join(directory, "packages/desktop");
    mkdirSync(join(desktop, "node_modules/.bin"), { recursive: true });
    mkdirSync(join(desktop, "node_modules/electron-builder"));
    writeFileSync(
      join(desktop, "node_modules/electron-builder/package.json"),
      JSON.stringify({
        name: "electron-builder",
        version: "1.0.0",
        bin: { "electron-builder": "../.bin/electron-builder" },
      }),
    );
    writeFileSync(
      join(directory, "package.json"),
      JSON.stringify({ private: true, workspaces: ["packages/desktop"] }),
    );
    writeFileSync(
      join(desktop, "package.json"),
      JSON.stringify({
        name: "desktop-fixture",
        private: true,
        devDependencies: { "electron-builder": "1.0.0" },
      }),
    );
    writeFileSync(
      join(desktop, "node_modules/.bin/electron-builder"),
      '#!/bin/sh\nprintf "workspace-builder\\n"\n',
      { mode: 0o755 },
    );
    const result = spawnSync("sh", ["-c", `${invocation} --version`], {
      cwd: desktop,
      encoding: "utf8",
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), "workspace-builder");
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("GitHub Actions are pinned to full commit SHAs", () => {
  for (const path of filesUnder(".github/workflows", (candidate) => candidate.endsWith(".yml"))) {
    const source = readFileSync(new URL(path, repoRoot), "utf8");
    for (const match of source.matchAll(/^\s*(?:-\s*)?uses:\s*(\S+)/gm)) {
      if (match[1].startsWith("./")) continue;
      assert.match(match[1], /@[0-9a-f]{40}$/, `${path}: ${match[1]}`);
    }
  }
});

test("npm release uses pinned actions and OIDC without credentials or cache", () => {
  const workflow = readFileSync(new URL(".github/workflows/npm-release.yml", repoRoot), "utf8");
  assert.match(workflow, /tags:\s*\n\s*- ["']v\*["']/);
  assert.match(workflow, /contents: read/);
  assert.match(workflow, /id-token: write/);
  assert.match(workflow, /runs-on: ubuntu-latest/);
  assert.match(workflow, /package-manager-cache: false/);
  assert.doesNotMatch(workflow, /NPM_TOKEN|NODE_AUTH_TOKEN|registry-url:|cache: ["']npm/);
  assert.match(workflow, /npm@11\.21\.0/);
  assert.match(workflow, /publish-release-packages\.mjs --tag "\$GITHUB_REF_NAME"/);
  for (const line of workflow.match(/^\s*-?\s*uses:.*$/gm))
    assert.match(line, /@[a-f0-9]{40}\s+# /);
});

test("release workflows attest binaries and publish separate checksums", () => {
  for (const [file, checksum] of [
    ["desktop-release.yml", "SHA256SUMS-desktop"],
    ["android-apk-release.yml", "SHA256SUMS-android.txt"],
  ]) {
    const workflow = readFileSync(new URL(`.github/workflows/${file}`, repoRoot), "utf8");
    assert.match(workflow, /attestations: write/);
    assert.match(workflow, /id-token: write/);
    assert.match(workflow, /actions\/attest-build-provenance@[a-f0-9]{40}\s+# /);
    assert.ok(workflow.includes(checksum));
    assert.match(workflow, /sha256/i);
  }
});

test("each desktop release job attests and checksums its uploaded assets", () => {
  const workflow = readFileSync(new URL(".github/workflows/desktop-release.yml", repoRoot), "utf8");
  const jobs = jobBlocks(workflow);
  for (const [job, suffix] of [
    ["publish-macos", "macos-"],
    ["publish-linux", "linux"],
    ["publish-windows", "windows"],
  ]) {
    const source = jobs.get(job).join("\n");
    assert.match(source, /id-token: write/);
    assert.match(source, /attestations: write/);
    assert.match(source, /actions\/attest-build-provenance@[a-f0-9]{40}/);
    assert.ok(source.includes(`SHA256SUMS-desktop-${suffix}`));
    assert.match(source, /release-checksums\.mjs/);
    assert.match(source, /upload-release-assets\.mjs/);
  }
  for (const extension of ["dmg", "zip", "exe", "AppImage", "deb", "rpm", "tar.gz"]) {
    assert.ok(workflow.includes(`release/*.${extension}`));
  }
});

test("release attestation jobs require checkout to match the workflow commit", () => {
  for (const [file, names] of [
    ["desktop-release.yml", ["publish-macos", "publish-linux", "publish-windows"]],
    ["android-apk-release.yml", ["publish-android-apk"]],
  ]) {
    const jobs = jobBlocks(readFileSync(new URL(`.github/workflows/${file}`, repoRoot), "utf8"));
    for (const name of names) {
      const job = jobs.get(name).join("\n");
      assert.match(job, /git rev-parse HEAD/);
      assert.match(job, /GITHUB_SHA/);
      assert.ok(job.indexOf("git rev-parse HEAD") < job.indexOf("attest-build-provenance"));
    }
  }
});

test("android release jobs check out the explicit tag ref and verify it before running release scripts", () => {
  const workflowSource = readFileSync(
    new URL(".github/workflows/android-apk-release.yml", repoRoot),
    "utf8",
  );
  const jobs = jobBlocks(workflowSource);
  const ensureRelease = jobs.get("ensure-release").join("\n");
  assert.match(
    ensureRelease,
    /^\s+ref: \$\{\{ startsWith\(env\.SOURCE_TAG, 'refs\/tags\/'\) && env\.SOURCE_TAG \|\| format\('refs\/tags\/\{0\}', env\.SOURCE_TAG\) \}\}$/m,
    "ensure-release",
  );
  const publishAndroid = jobs.get("publish-android-apk").join("\n");
  assert.match(publishAndroid, /^\s+ref: \$\{\{ env\.CHECKOUT_REF \}\}$/m, "publish-android-apk");
  assert.match(
    workflowSource,
    /^\s+CHECKOUT_REF: \$\{\{ github\.event_name == 'workflow_dispatch' && \(github\.event\.inputs\.checkout_ref \|\| \(startsWith\(github\.event\.inputs\.tag, 'refs\/tags\/'\) && github\.event\.inputs\.tag \|\| format\('refs\/tags\/\{0\}', github\.event\.inputs\.tag\)\)\) \|\| github\.ref \}\}$/m,
  );

  const verifyStep = ensureRelease.indexOf("Verify checkout is the release tag");
  assert.ok(verifyStep >= 0, "ensure-release verifies the checkout");
  const verifyScript = ensureRelease.slice(
    verifyStep,
    ensureRelease.indexOf("- name:", verifyStep + 1),
  );
  assert.match(verifyScript, /git rev-parse HEAD/);
  assert.ok(verifyScript.includes('git rev-parse "refs/tags/${SOURCE_TAG#refs/tags/}^{commit}"'));
  assert.ok(verifyStep < ensureRelease.indexOf("emit-release-env.mjs"));
});

test("npm publication serializes releases and runs checksum tests in CI", () => {
  const workflow = readFileSync(new URL(".github/workflows/npm-release.yml", repoRoot), "utf8");
  assert.match(workflow, /concurrency:\s*\n\s*group: npm-release\s*\n\s*queue: max/);
  const ci = readFileSync(ciWorkflowPath, "utf8");
  assert.match(ci, /Validate CI contracts\n\s*run:.*scripts\/release-checksums\.test\.mjs/);
});

test("desktop rollout validates the release tag before changing manifests", () => {
  const jobs = jobBlocks(
    readFileSync(new URL(".github/workflows/desktop-release.yml", repoRoot), "utf8"),
  );
  for (const name of ["publish-macos", "publish-linux", "publish-windows", "finalize-rollout"]) {
    const source = jobs.get(name).join("\n");
    assert.match(source, /git rev-parse.*SOURCE_TAG/);
    assert.ok(
      source.indexOf("git rev-parse") <
        (name === "finalize-rollout"
          ? source.indexOf("gh release delete-asset")
          : source.indexOf("attest-build-provenance")),
    );
  }
});

test("desktop attestation runs after release asset upload", () => {
  const jobs = jobBlocks(
    readFileSync(new URL(".github/workflows/desktop-release.yml", repoRoot), "utf8"),
  );
  for (const name of ["publish-macos", "publish-linux", "publish-windows"]) {
    const source = jobs.get(name).join("\n");
    assert.ok(
      source.indexOf("upload-release-assets.mjs") < source.indexOf("attest-build-provenance"),
    );
    assert.match(source, /SOURCE_TAG#refs\/tags\//);
  }
});

test("npm release offers a main-only canary with trusted publishing", () => {
  const workflow = readFileSync(new URL(".github/workflows/npm-release.yml", repoRoot), "utf8");
  assert.match(workflow, /workflow_dispatch:/);
  assert.match(
    workflow,
    /if: github\.event_name == 'workflow_dispatch'[\s\S]*?REF: \${{ github\.ref }}[\s\S]*?run: test "\$REF" = refs\/heads\/main/,
  );
  assert.match(workflow, /default: "@getpaseo\/highlight"/);
  assert.match(workflow, /dry_run:[\s\S]*?default: false/);
  assert.match(workflow, /--tag canary/);
  assert.match(workflow, /id-token: write/);
  assert.match(workflow, /contents: read/);
  assert.match(workflow, /package-manager-cache: false/);
  assert.doesNotMatch(workflow, /NPM_TOKEN/);
  const actions = [...workflow.matchAll(/uses:\s*([^\s#]+)/g)];
  assert.ok(actions.length > 0);
  for (const [, action] of actions) assert.match(action, /@[a-f0-9]{40}$/);
});

test("no Nix workflow can write to the repository or self-heal the hash", () => {
  assert.equal(
    existsSync(new URL(".github/workflows/nix-update-hash.yml", repoRoot)),
    false,
    ".github/workflows/nix-update-hash.yml must not exist",
  );

  const nixWorkflows = [];
  for (const path of filesUnder(".github/workflows", (candidate) => /\.ya?ml$/.test(candidate))) {
    const source = readFileSync(new URL(path, repoRoot), "utf8");
    if (!/\bnix build\b/.test(source)) continue;
    nixWorkflows.push(path);

    const topLevel = source.split(/\njobs:\r?\n/, 1)[0];
    const permBlock = topLevel.match(/^permissions:\s*\n((?:[ \t]+[^\n]+\n?)*)/m);
    assert.ok(permBlock, `${path} must declare top-level permissions`);
    const permLines = permBlock[1]
      .split("\n")
      .map((line) => line.trim())
      .filter(Boolean);
    assert.deepEqual(permLines, ["contents: read"], `${path} must have contents: read only`);
    assert.doesNotMatch(source, /^[ \t]+permissions:/m, `${path} must not override permissions`);
    assert.doesNotMatch(source, /actions\/create-github-app-token/, path);
    assert.doesNotMatch(source, /\bgit\s+push\b/, path);
  }
  assert.ok(nixWorkflows.length > 0, "expected at least one Nix build workflow");

  const nixWorkflow = readFileSync(nixWorkflowPath, "utf8");
  assert.doesNotMatch(nixWorkflow, /update-nix\.sh|fix-lockfile\.mjs|actions\/setup-node/);
});

test("ci.yml verifies nix/npm-deps.hash when Nix inputs change", () => {
  const ci = readFileSync(ciWorkflowPath, "utf8");
  const quality = jobBlocks(ci).get("quality").join("\n");
  assert.match(quality, /uses: cachix\/install-nix-action@[0-9a-f]{40}/);
  assert.match(quality, /run: \.\/scripts\/update-nix\.sh --check$/m);
  const nixInstallStep = quality.match(
    /- name: Install Nix\n\s+if: \$\{\{ (.+) \}\}\n\s+uses: cachix\/install-nix-action/,
  );
  assert.ok(nixInstallStep, "quality installs Nix for nix_hash");
  assert.match(nixInstallStep[1], /needs\.changes\.outputs\.nix_hash != 'false'/);
});

test("every installable lockfile entry can be fetched by Nix", () => {
  const lockfile = JSON.parse(readFileSync(new URL("package-lock.json", repoRoot), "utf8"));
  const incomplete = [];
  for (const [key, entry] of Object.entries(lockfile.packages ?? {})) {
    if (!key.includes("node_modules/") || entry.link || entry.inBundle) continue;
    const hasHttpUrl = typeof entry.resolved === "string" && /^https?:\/\//.test(entry.resolved);
    const hasIntegrity = typeof entry.integrity === "string" && entry.integrity.length > 0;
    if (!hasHttpUrl || !hasIntegrity) {
      incomplete.push(key);
    }
  }
  assert.equal(
    incomplete.length,
    0,
    `package-lock.json entries cannot be fetched by Nix (${incomplete.join(", ")}). Run: node scripts/fix-lockfile.mjs`,
  );
});

test("update-nix.sh --check reports the exact expected hash when stale without mutating the lockfile", () => {
  const scriptSource = readFileSync(new URL("scripts/update-nix.sh", repoRoot), "utf8");
  const directory = mkdtempSync(join(tmpdir(), "update-nix-check-"));
  try {
    mkdirSync(join(directory, "scripts"), { recursive: true });
    mkdirSync(join(directory, "nix"), { recursive: true });
    mkdirSync(join(directory, "bin"), { recursive: true });

    writeFileSync(join(directory, "scripts/update-nix.sh"), scriptSource, { mode: 0o755 });
    writeFileSync(
      join(directory, "scripts/fix-lockfile.mjs"),
      'throw new Error("fix-lockfile.mjs must not run in --check mode");\n',
    );
    writeFileSync(
      join(directory, "flake.lock"),
      JSON.stringify({
        nodes: { nixpkgs: { locked: { owner: "NixOS", repo: "nixpkgs", rev: "abc" } } },
      }),
    );
    const lockContent = JSON.stringify({ lockfileVersion: 3, packages: {} }) + "\n";
    writeFileSync(join(directory, "package-lock.json"), lockContent);
    writeFileSync(join(directory, "bin/nix"), '#!/bin/sh\nprintf "sha256-expectedHash123=\\n"\n', {
      mode: 0o755,
    });

    const env = { ...process.env, PATH: `${join(directory, "bin")}:${process.env.PATH}` };
    const scriptPath = join(directory, "scripts/update-nix.sh");

    writeFileSync(join(directory, "nix/npm-deps.hash"), "sha256-staleHash000=\n");
    const stale = spawnSync("bash", [scriptPath, "--check"], { encoding: "utf8", env });
    assert.notEqual(stale.status, 0);
    assert.match(stale.stdout + stale.stderr, /sha256-staleHash000=/);
    assert.match(stale.stdout + stale.stderr, /sha256-expectedHash123=/);
    assert.match(stale.stdout + stale.stderr, /\.\/scripts\/update-nix\.sh/);
    assert.equal(readFileSync(join(directory, "package-lock.json"), "utf8"), lockContent);

    writeFileSync(join(directory, "nix/npm-deps.hash"), "sha256-expectedHash123=\n");
    const fresh = spawnSync("bash", [scriptPath, "--check"], { encoding: "utf8", env });
    assert.equal(fresh.status, 0, fresh.stdout + fresh.stderr);
    assert.equal(readFileSync(join(directory, "package-lock.json"), "utf8"), lockContent);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

// FORK(ruby-skip): hosts without Ruby skip the workflow YAML checks.
test(
  "nightly workflow builds signed GPUI macOS and Linux x64 in parallel with Electron",
  { skip: !hasRuby && "ruby is not installed" },
  () => {
    const workflowSource = readFileSync(new URL(".github/workflows/nightly.yml", repoRoot), "utf8");
    const parsed = loadWorkflowYaml(".github/workflows/nightly.yml");
    assert.equal(parsed.name, "Nightly");
    assert.deepEqual(parsed.permissions, { contents: "read" });
    assert.equal(parsed.concurrency["cancel-in-progress"], false);
    for (const line of workflowSource.match(/^\s*-?\s*uses:.*$/gm)) {
      assert.match(line, /@[a-f0-9]{40}\s+# /);
    }

    const linuxDepsStep = parsed.jobs["gpui-linux"].steps.find(
      (step) => step.name === "Install Linux GPUI build dependencies",
    );
    assert.ok(linuxDepsStep, "linux deps step exists");
    assert.equal(linuxDepsStep.run, "bash scripts/install-gpui-linux-deps.sh");
    const linuxDeps = readFileSync(new URL("scripts/install-gpui-linux-deps.sh", repoRoot), "utf8");
    assert.match(linuxDeps, /\blibfontconfig-dev\b/);
    assert.match(linuxDeps, /\blibfreetype-dev\b/);

    for (const [jobName, platformDir, buildStepName] of [
      ["gpui-macos", "macos", "Build macOS GPUI app bundle"],
      ["gpui-linux", "linux", "Build, package, and smoke-check Linux x64 GPUI archive"],
    ]) {
      const job = parsed.jobs[jobName];
      assert.deepEqual(job.permissions, { contents: "read" });
      assert.equal(job.needs, "plan");
      const checkoutStep = job.steps.find((step) => step.uses?.startsWith("actions/checkout@"));
      assert.equal(checkoutStep?.with?.ref, "${{ needs.plan.outputs.commit }}");
      const verifyShaStep = job.steps.find(
        (step) => step.name === "Verify checked-out Nightly commit",
      );
      assert.ok(verifyShaStep, `${jobName} verifies checked-out commit`);
      const cacheStep = job.steps.find((step) => step.name === "Cache Cargo and GPUI target");
      assert.ok(cacheStep, `${jobName} cache step exists`);
      assert.match(cacheStep.with.path, new RegExp(`\\.artifacts/gpui/${platformDir}/native-deps`));
      const clearCmakeStep = job.steps.find(
        (step) => step.name === "Clear restored CMake cache before configure",
      );
      assert.ok(clearCmakeStep, `${jobName} clears restored CMakeCache.txt`);
      const buildStep = job.steps.find((step) => step.name === buildStepName);
      assert.equal(
        buildStep?.env?.RN_GPUI_NATIVE_DEPS_CACHE,
        `\${{ github.workspace }}/.artifacts/gpui/${platformDir}/native-deps`,
      );
    }

    const macosJob = parsed.jobs["gpui-macos"];
    assert.match(
      macosJob.outputs.signed_notarized,
      /steps\.signing_secrets\.outputs\.enabled == 'true' && steps\.sign_notarize\.outcome == 'success'/,
    );
    assert.equal(macosJob.outputs.artifact_id, "${{ steps.upload_macos.outputs.artifact-id }}");
    assert.equal(
      parsed.jobs["gpui-linux"].outputs.artifact_id,
      "${{ steps.upload_linux.outputs.artifact-id }}",
    );

    const planJob = parsed.jobs.plan;
    const saveStep = planJob.steps.find((step) => step.name === "Save the draft release");
    assert.ok(saveStep, "save draft release step exists");
    assert.match(saveStep.run, /node scripts\/nightly-release\.mjs find-release/);
    assert.doesNotMatch(saveStep.run, /gh api[^\n]*--jq[^\n]*--arg/);

    const publishJob = parsed.jobs.publish;
    assert.deepEqual(publishJob.needs, [
      "plan",
      "desktop",
      "gpui-macos",
      "gpui-linux",
      "npm",
      "android",
      "ios",
    ]);
    assert.match(publishJob.if, /!cancelled\(\)/);
    const downloads = publishJob.steps.filter((step) =>
      step.uses?.startsWith("actions/download-artifact@"),
    );
    assert.deepEqual(
      downloads.map((step) => step.with["artifact-ids"]),
      [
        "${{ needs.gpui-macos.outputs.artifact_id }}",
        "${{ needs.gpui-linux.outputs.artifact_id }}",
      ],
    );
    assert.equal(downloads[0]["continue-on-error"], true);
    assert.equal(downloads[1]["continue-on-error"], true);
    assert.match(downloads[0].if, /needs\.gpui-macos\.outputs\.signed_notarized == 'true'/);
  },
);

// FORK(ruby-skip): hosts without Ruby skip the workflow YAML checks.
test(
  "Nightly iOS passes nightly.json via workflow artifact under least-privilege permissions and gives ASC processing a 60-minute budget",
  { skip: !hasRuby && "ruby is not installed" },
  () => {
    const nightlyParsed = loadWorkflowYaml(".github/workflows/nightly.yml");

    const planJob = nightlyParsed.jobs.plan;
    const uploadStateStep = planJob.steps.find((step) =>
      step.uses?.startsWith("actions/upload-artifact@"),
    );
    assert.ok(uploadStateStep, "plan uploads nightly.json as a workflow artifact");
    assert.equal(uploadStateStep.with.path, "nightly/nightly.json");
    assert.equal(uploadStateStep["continue-on-error"], true);
    assert.match(uploadStateStep.if, /steps\.mode\.outputs\.publish == 'true'/);
    assert.match(uploadStateStep.if, /steps\.plan\.outputs\.action == 'build'/);
    assert.match(uploadStateStep.if, /' ios '/);
    assert.ok(planJob.outputs.state_artifact_name, "plan exposes state_artifact_name output");
    assert.equal(planJob.outputs.release_lookup, undefined);

    const iosJob = nightlyParsed.jobs.ios;
    assert.equal(iosJob["timeout-minutes"], 90);
    assert.deepEqual(iosJob.permissions, { contents: "read", packages: "read" });
    const downloadStateStep = iosJob.steps.find((step) =>
      step.uses?.startsWith("actions/download-artifact@"),
    );
    assert.ok(downloadStateStep, "ios downloads nightly.json via workflow artifact");
    assert.equal(downloadStateStep.if, "needs.plan.outputs.action == 'build'");
    assert.equal(downloadStateStep.with.name, "${{ needs.plan.outputs.state_artifact_name }}");
    assert.equal(downloadStateStep.with.path, "nightly");
    for (const step of iosJob.steps) {
      if (typeof step.run === "string") {
        assert.doesNotMatch(
          step.run,
          /gh release download/,
          "ios job must not download nightly.json from a draft release under contents: read",
        );
      }
    }

    const easNightlyParsed = loadWorkflowYaml("packages/app/.eas/workflows/nightly-ios.yml");
    assert.equal(easNightlyParsed.jobs.distribute_ios.params.wait_processing_timeout_seconds, 3600);
    assert.ok(easNightlyParsed.jobs.check_review.outputs.status);
    assert.ok(easNightlyParsed.jobs.check_review.outputs.target_build_number);
    assert.equal(easNightlyParsed.jobs.check_review.outputs.should_build, undefined);
    assert.equal(easNightlyParsed.jobs.check_review.outputs.should_distribute_existing, undefined);

    const distributeExisting = easNightlyParsed.jobs.distribute_existing_ios;
    assert.ok(distributeExisting, "nightly-ios.yml defines distribute_existing_ios recovery job");
    assert.deepEqual(distributeExisting.needs, ["check_review"]);
    assert.equal(
      distributeExisting.env?.APP_BUILD_VERSION,
      "${{ needs.check_review.outputs.target_build_number }}",
    );
    assert.equal(distributeExisting.env?.TESTFLIGHT_CHANGELOG, "${{ inputs.changelog }}");
    const distributeRunStep = distributeExisting.steps.find((step) =>
      step.run?.includes("distribute_existing_nightly_build"),
    );
    assert.ok(distributeRunStep, "distribute_existing_ios invokes Fastlane recovery lane");
    assert.doesNotMatch(distributeRunStep.run, /\$\{\{\s*inputs\.changelog\s*\}\}/);

    const verifyJob = easNightlyParsed.jobs.verify_beta_state;
    assert.deepEqual(verifyJob.after, [
      "check_review",
      "build_ios",
      "distribute_ios",
      "distribute_existing_ios",
    ]);
    assert.equal(verifyJob.needs, undefined);
    for (const [jobId, job] of Object.entries(easNightlyParsed.jobs)) {
      if (typeof job.if === "string") {
        assert.ok(
          job.if.length <= 250,
          `EAS workflow job ${jobId} if condition exceeds 250-char schema limit (${job.if.length})`,
        );
      }
    }
  },
);

test("Rust CI verifies the TS provider recordings against the Rust replays", () => {
  const rust = readFileSync(ciWorkflowPath, "utf8").split("\n  rust:\n")[1];
  assert.match(rust, /bash scripts\/ci\/provider-parity\.sh github/);
  assert.doesNotMatch(rust, /claude-worker|PASEO_TEST_CLAUDE_WORKER/);
});

test(
  "upstream triage runs under the jj Git shim and fails closed on unreadable history",
  { skip: process.platform === "win32" },
  () => {
    const root = mkdtempSync(join(tmpdir(), "paseo triage "));
    try {
      writeFileSync(
        join(root, "git"),
        `#!/bin/bash
set -eu
case "$1" in
  rev-parse) if [[ "$2" = --show-toplevel ]]; then pwd; else echo abc123456; fi ;;
  rev-list) [[ "$FAIL" != range ]] && echo abc123456 ;;
  show) [[ "$FAIL" != files ]] && echo packages/server/src/server/agent/providers/claude/agent.test.ts ;;
  log) echo "Claude test" ;;
  *) exit 42 ;;
esac`,
        { mode: 0o755 },
      );
      const run = (fail) =>
        spawnSync(
          "bash",
          [fileURLToPath(new URL("scripts/upstream-triage.sh", repoRoot)), "a", "b", "--dry-run"],
          {
            cwd: root,
            encoding: "utf8",
            env: { ...process.env, PATH: root + ":" + process.env.PATH, FAIL: fail },
          },
        );
      const result = run("");
      assert.equal(result.status, 0, result.stderr);
      assert.match(result.stdout, /abc123456.*claude-parity.*untriaged/);
      for (const failure of ["range", "files"]) assert.notEqual(run(failure).status, 0);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);

test(
  "the provider deploy check caches passing replays and upstream sync checks both daemons before push",
  { skip: process.platform === "win32" },
  () => {
    const root = mkdtempSync(join(tmpdir(), "paseo parity "));
    const script = fileURLToPath(new URL("scripts/ci/provider-parity.sh", repoRoot));
    try {
      mkdirSync(join(root, "rust"));
      const stub = (name, source) =>
        writeFileSync(join(root, name), "#!/bin/bash\nset -eu\n" + source, { mode: 0o755 });
      stub("git", 'if [ "$1" = hash-object ]; then cat; else echo "$KEY"; fi');
      const testResults = Object.entries({
        "claude/agent.sub-agent-replay": [""],
        "claude/background-work": [""],
        "codex-interrupted-turn-terminals": [""],
        "codex-app-server-agent": [
          "records Codex runtime safety with loaded child threads for RS parity",
          "records plan approval and compaction for RS parity",
          "records Codex conversation for RS parity",
          "rewinds a legacy conversation with a bounded fork on Codex without thread/rollback for RS parity",
        ],
      }).map(([name, tests]) => ({
        name: `/providers/${name}.test.ts`,
        assertionResults: tests.map((title) => ({ status: "passed", title })),
      }));
      stub(
        "npm",
        `case "$*" in
  "run build:server-deps"|*"Codex runtime safety"*) exit 0 ;;
  *"-w @getpaseo/app"*)
    for arg in "$@"; do
      if [[ "$arg" = --outputFile.json=* ]]; then cp "$SCENARIOS" "\${arg#*=}"; fi
    done
    exit 0 ;;
  "run test:parity "*)
    test -x "$PASEO_PARITY_RS_BIN"
    test -x "$PASEO_PARITY_FAKE_ACP"
    for arg in "$@"; do
      if [[ "$arg" = --outputFile.json=* ]]; then
        status=passed
        if [[ "$FAIL" = skip-rs ]]; then status=skipped; fi
        sed 's/"rs-status"/"'"$status"'"/g' "$SCENARIOS" > "\${arg#*=}"
      fi
    done
    exit 0 ;;
esac
echo ts >> "$LOG"
[[ "$*" = *codex-interrupted-turn-terminals.test.ts* && "$*" = *"for RS parity"* ]]
[ "$FAIL" != ts ]
for arg in "$@"; do
  if [[ "$arg" = --outputFile.json=* ]]; then
    if [ "$FAIL" = empty-ts ]; then
      echo '{"testResults":[]}' > "\${arg#*=}"
    else
      echo '${JSON.stringify({ testResults })}' > "\${arg#*=}"
    fi
  fi
done`,
      );
      mkdirSync(join(root, "packages/server"), { recursive: true });
      stub(
        "npx",
        `for arg in "$@"; do
  if [[ "$arg" = --outputFile.json=* ]]; then cp "$SCENARIOS" "\${arg#*=}"; fi
done`,
      );
      const scenarios = join(root, "scenarios.json");
      const passed = (title) => ({ title, status: "passed" });
      const parity = [
        "paged catch-up returns the whole timeline across pages",
        "answering a permission after the turn was cancelled is rejected",
        "two permission requests can be pending at once",
      ];
      const assertionResults = [
        ...parity.map((title) => passed(`ts: ${title}`)),
        ...parity.map((title) => ({ title: `rs: ${title}`, status: "rs-status" })),
        ...[
          "routed PTY accepts SGR input after resize and ignores legacy mouse messages",
          "one result per destination",
          "offline update once",
          "scopes failover",
          "external trial ending in pass",
          "external trial ending in fail",
          "sends xterm SGR",
          "ordinary shell clicks",
        ].map(passed),
      ];
      writeFileSync(scenarios, JSON.stringify({ testResults: [{ assertionResults }] }));
      // The script requires a passing test for each recording in the checkout.
      const recordings = join(root, "rust/crates/agents/tests/fixtures/claude-native");
      mkdirSync(recordings, { recursive: true });
      writeFileSync(join(recordings, "question.case.jsonl"), "");
      stub(
        "cargo",
        `case "$*" in
  *"--lib claude_native"*)
    if [ "$FAIL" != native_case ]; then echo "test parity::claude_native_parity_question ... ok"; fi
    exit 0 ;;
  *"--test lifecycle"*)
    for name in transport inventory; do
      if [ "$FAIL" != "native_$name" ]; then echo "test claude_native_$name ... ok"; fi
    done
    exit 0 ;;
  *"--test upgrade"*) echo "test holder_fixture_routed_failover ... ok"; exit 0 ;;
  *"--bin paseo"*|*"--test e2e"*)
    name=paseo
    if [[ "$*" = *"--test e2e"* ]]; then name=e2e; fi
    echo '{"reason":"compiler-artifact","target":{"name":"'$name'"},"executable":"/bin/bash"}'
    exit 0 ;;
esac
if [[ "$*" = *"--test codex_native"* ]]; then
  for name in plan_compaction conversation conversation_rewind withdrawn_sibling; do
    if [ "$FAIL" != "codex_$name" ]; then echo "test codex_provider_parity_$name ... ok"; fi
  done
  exit 0
fi
echo rs >> "$LOG"
[[ "$*" = *provider_parity* && "$CARGO_TERM_COLOR" = never ]]
[ "$FAIL" != rs ]
for name in tasks subagents runtime_safety events wakeups native_projection native_subagents; do
  if [ "$FAIL" != "$name" ]; then echo "test fixture::claude_provider_parity_$name ... ok"; fi
done
echo "test fixture::provider_parity_bash_preserves_user_startup_and_restores_shims ... ok"
for name in interrupted_terminals runtime_safety child_compaction; do
  if [ "$FAIL" != "codex_$name" ]; then echo "test fixture::codex_provider_parity_$name ... ok"; fi
done`,
      );
      const log = join(root, "runs");
      const run = (key, fail = "", mode = "deploy") =>
        spawnSync("bash", [script, mode], {
          cwd: root,
          encoding: "utf8",
          env: {
            ...process.env,
            PATH: root + ":" + process.env.PATH,
            RS_CI_STATE: root,
            KEY: key,
            FAIL: fail,
            LOG: log,
            SCENARIOS: scenarios,
            CARGO_TERM_COLOR: "always",
          },
        });
      for (const failure of [
        "ts",
        "empty-ts",
        "rs",
        "tasks",
        "subagents",
        "runtime_safety",
        "native_projection",
        "codex_interrupted_terminals",
        "codex_runtime_safety",
        "codex_plan_compaction",
        "codex_conversation",
        "codex_conversation_rewind",
        "codex_child_compaction",
      ]) {
        assert.notEqual(run("one", failure).status, 0);
      }
      for (const key of ["one", "one", "two"]) {
        const outcome = run(key);
        assert.equal(outcome.status, 0, outcome.stderr);
      }
      assert.deepEqual(readFileSync(log, "utf8").trim().split("\n"), [
        "ts",
        "ts",
        ...Array(13).fill(["ts", "rs"]).flat(),
      ]);
      // Same inputs already passed deploy. A merge must still exercise both drivers.
      for (const failure of [
        "rs",
        "skip-rs",
        "native_case",
        "native_transport",
        "native_inventory",
      ]) {
        assert.notEqual(run("two", failure, "sync").status, 0);
      }
      const sync = run("two", "", "sync");
      assert.equal(sync.status, 0, sync.stderr);
      const job = readFileSync(new URL("scripts/upstream-sync.sh", repoRoot), "utf8");
      assert.match(
        job,
        /check parity bash scripts\/ci\/provider-parity.sh sync[\s\S]+push --quiet/,
      );
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);

test("RS desktop builds server dependencies once", { skip: process.platform === "win32" }, () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-desktop-deps-"));
  try {
    for (const dir of ["scripts", "packages/app/dist", "packages/desktop", "rust/debug", "bin"]) {
      mkdirSync(join(root, dir), { recursive: true });
    }
    for (const file of [
      "scripts/build-desktop-rs.mjs",
      "scripts/build-revision.mjs",
      "packages/app/build-env.cjs",
    ]) {
      copyFileSync(new URL(file, repoRoot), join(root, file));
    }
    writeFileSync(join(root, "packages/app/dist/index.html"), "<head></head>");
    writeFileSync(join(root, "rust/debug/paseo"), "");
    for (const [name, body] of Object.entries({
      cargo: `printf '{"target_directory":"%s"}' "$PWD"`,
      npm: 'echo "npm $*"',
      node: "exit 0",
      npx: 'echo "npx $1"',
    })) {
      writeFileSync(join(root, "bin", name), "#!/bin/sh\n" + body, { mode: 0o755 });
    }
    for (const skip of ["0", "1"]) {
      const output = execFileSync(process.execPath, ["scripts/build-desktop-rs.mjs"], {
        cwd: root,
        encoding: "utf8",
        env: {
          HOME: root,
          PATH: join(root, "bin"),
          PASEO_BUILD_REVISION: "123456789",
          PASEO_BUILD_STAMP: "2612250000",
          PASEO_RS_CARGO_PROFILE: "dev",
          PASEO_RS_SKIP_APP_DEPS: skip,
          PASEO_RS_SKIP_WEB: "1",
        },
      });
      assert.deepEqual(
        output.split("\n").filter((line) => /^np[mx] /.test(line)),
        [
          ...(skip === "1"
            ? ["npm run build:server"]
            : [
                "npm run build:app-deps",
                "npm run build --workspace=@getpaseo/server",
                "npm run build --workspace=@getpaseo/cli",
              ]),
          "npm run build:main",
          "npx electron-builder",
        ],
      );
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test(
  "RS deploys run the provider check before Cargo, even when reusing the web export",
  { skip: process.platform === "win32" },
  () => {
    const root = realpathSync(mkdtempSync(join(tmpdir(), "paseo rs build ")));
    try {
      for (const dir of ["rust", "scripts/ci", "bin", "node_modules", "packages/app"]) {
        mkdirSync(join(root, dir), { recursive: true });
      }
      writeFileSync(
        join(root, "packages/app/build-env.cjs"),
        readFileSync(new URL("packages/app/build-env.cjs", repoRoot)),
      );
      for (const name of ["build-desktop-rs.mjs", "build-revision.mjs"]) {
        writeFileSync(
          join(root, "scripts", name),
          readFileSync(new URL(`scripts/${name}`, repoRoot)),
        );
      }
      writeFileSync(
        join(root, "scripts/ci/provider-parity.sh"),
        'test "$1" = deploy && echo "$TEST_VERSION" >> "$TEST_GATE"',
      );
      const command = (name, source) =>
        writeFileSync(join(root, "bin", name), "#!/bin/sh\nset -eu\n" + source, { mode: 0o755 });
      command("git", "echo fixture");
      command("npm", "exit 0");
      // Stop at the Cargo boundary so neither wrapper can stage or install anything.
      command("cargo", 'echo "$TEST_VERSION" > "$TEST_CAPTURE"\nexit 47');
      const env = {
        ...process.env,
        HOME: root,
        PATH: join(root, "bin") + ":" + process.env.PATH,
        PASEO_RS_HOME: root,
        PASEO_DEPLOY_SRC: root,
        PASEO_DEPLOY_REPO: root,
        PASEO_BUILD_REVISION: "123456789",
        PASEO_BUILD_STAMP: "2612140748",
        PASEO_RS_SKIP_APP_DEPS: "1",
        PASEO_RS_SKIP_WEB: "1",
        PASEO_RS_CARGO_PROFILE: "deploy",
        TEST_GATE: join(root, "gates"),
        TEST_CAPTURE: join(root, "cargo-input"),
      };
      delete env.PASEO_ET_TUNNEL_SDK_DIR;
      for (const [executable, args, version] of [
        ["bash", [fileURLToPath(new URL("rust/scripts/paseo-rs-deploy-linux", repoRoot))], "linux"],
        [process.execPath, ["scripts/build-desktop-rs.mjs", "--mac", "dir"], "mac"],
      ]) {
        const result = spawnSync(executable, args, {
          cwd: root,
          env: { ...env, TEST_VERSION: version },
          encoding: "utf8",
        });
        assert.equal(readFileSync(env.TEST_CAPTURE, "utf8"), version + "\n", result.stderr);
        rmSync(env.TEST_CAPTURE);
      }
      assert.equal(readFileSync(env.TEST_GATE, "utf8"), "linux\nmac\n");
      // A rollback to a commit from before the native Claude transport embeds that commit's worker.
      const workerScript = join(root, "packages/server/scripts/build-claude-worker.mjs");
      const worker = join(root, "packages/server/dist/rs-claude-worker.mjs");
      mkdirSync(join(root, "packages/server/scripts"), { recursive: true });
      mkdirSync(join(root, "packages/server/dist"));
      writeFileSync(workerScript, "");
      writeFileSync(worker, "stale");
      command(
        "npm",
        `if [ "$*" = "run build:claude-worker --workspace=@getpaseo/server" ]; then
  printf '%s' "$TEST_VERSION" > "${worker}"
fi`,
      );
      command("cargo", 'cat "$PASEO_BUNDLED_CLAUDE_WORKER" > "$TEST_CAPTURE"\nexit 47');
      const rollback = spawnSync(
        "bash",
        [fileURLToPath(new URL("rust/scripts/paseo-rs-deploy-linux", repoRoot))],
        { cwd: root, env: { ...env, TEST_VERSION: "rollback" }, encoding: "utf8" },
      );
      assert.equal(readFileSync(env.TEST_CAPTURE, "utf8"), "rollback", rollback.stderr);
      rmSync(workerScript);
      command("npm", "exit 0");
      command("cargo", 'echo "$TEST_VERSION" > "$TEST_CAPTURE"\nexit 47');
      // A host can install the standalone pool after the wrappers. Reuse the same checkout
      // to exercise warm dependency stamps. Stop at Cargo as above.
      mkdirSync(join(root, ".local/bin"), { recursive: true });
      const pool = join(root, ".local/bin/paseo-build");
      const phases = join(root, "phases");
      writeFileSync(
        pool,
        `#!/bin/sh
set -eu
[ "$1 $2" = "exec --" ] || exit 91
shift 2
phase="$*"
echo "\${phase##* claim }" >> "$TEST_PHASES"
exec "$@"
`,
        { mode: 0o755 },
      );
      const wrapper = fileURLToPath(new URL("rust/scripts/paseo-rs-deploy-linux", repoRoot));
      const build = () =>
        spawnSync("bash", [wrapper], {
          cwd: root,
          env: { ...env, TEST_VERSION: "pooled", TEST_PHASES: phases },
          encoding: "utf8",
        });
      const pooled = build();
      assert.equal(pooled.status, 47, pooled.stderr);
      assert.equal(readFileSync(env.TEST_CAPTURE, "utf8"), "pooled\n");
      assert.deepEqual(readFileSync(phases, "utf8").trim().split("\n"), [
        "bash scripts/ci/provider-parity.sh deploy",
        "nice cargo build --profile deploy -j2 -p paseo-daemon",
      ]);

      // A pool failure must never rerun the command without a permit.
      writeFileSync(pool, "#!/bin/sh\nexit 93\n");
      rmSync(join(root, ".paseo-app-highlight.key"));
      assert.equal(build().status, 93);
      assert.equal(existsSync(join(root, ".paseo-app-highlight.key")), false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);

test(
  "Mac deployment clones bundles and preserves metadata on APFS",
  {
    skip: process.platform !== "darwin",
  },
  () => {
    execFileSync("bash", ["rust/scripts/test-mac-deploy-staging.sh"], { cwd: repoRoot });
  },
);

test(
  "Mac deploy --build stages the app and never starts an upgrade",
  { skip: process.platform !== "darwin" },
  () => {
    const wrapper = new URL("rust/scripts/paseo-rs-deploy-mac", repoRoot);
    const root = mkdtempSync(join(tmpdir(), "paseo-mac-build-"));
    const app = join(root, "Built.app");
    const live = join(root, "Live.app/Contents/Resources/bin");
    mkdirSync(join(app, "Contents"), { recursive: true });
    mkdirSync(live, { recursive: true });
    writeFileSync(join(live, "paseo"), '#!/bin/bash\necho "$*" >> "$PASEO_RS_HOME/live-calls"\n', {
      mode: 0o755,
    });
    try {
      const run = spawnSync("bash", [wrapper.pathname, "--build", app], {
        encoding: "utf8",
        env: {
          ...process.env,
          HOME: root,
          PASEO_RS_HOME: root,
          PASEO_DEPLOY_WORK: join(root, "work"),
          PASEO_DEPLOY_APP: join(root, "Live.app"),
          PASEO_BUILD_REVISION: "123456789",
        },
      });
      assert.equal(run.status, 0, run.stderr);
      const [, staged] = /^BUILT 123456789 (.+)\n$/.exec(run.stdout);
      assert.ok(existsSync(join(staged, "Contents")));
      assert.equal(existsSync(join(root, "live-calls")), false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  },
);

test("Mac deploy reuses the commit CI fetched and fetches missing or manual targets", () => {
  const wrapper = new URL("rust/scripts/paseo-rs-deploy-mac", repoRoot);
  const root = mkdtempSync(join(tmpdir(), "paseo-mac-fetch-"));
  const drive = `
jj() { echo fetch >&2; return 42; }
git() {
  if [[ "$*" == *"rev-parse"* ]]; then echo "$LOCAL_REV"; return 0; fi
  echo build >&2; return 43
}
export -f jj git
bash "$1" "$2"
`;
  try {
    for (const [phase, local, target, fetch] of [
      ["queued", "123456789", "123456789", false],
      ["queued", "", "123456789", true],
      ["queued", "123456789", "abcdef123", true],
      ["", "123456789", "123456789", true],
      ["queued", "123456789", "origin/main", true],
    ]) {
      const result = spawnSync("bash", ["-c", drive, "test", wrapper.pathname, target], {
        cwd: root,
        encoding: "utf8",
        env: {
          ...process.env,
          HOME: root,
          PASEO_RS_HOME: root,
          PASEO_DEPLOY_WORK: root,
          PASEO_DEPLOY_REPO: root,
          PASEO_BUILD_REVISION: "123456789",
          RS_CI_PHASE: phase,
          LOCAL_REV: local,
        },
      });
      assert.equal(result.status, fetch ? 42 : 43, result.stderr);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

// What rs-ci needs from the wrapper's --build: a staged app, named on the marker line.
const buildStub = `if [ "$1" = --build ]; then
  app="$HOME/work/stage-$2/Paseo RS.app"
  mkdir -p "$app"
  echo "BUILT $2 $app"
  exit 0
fi`;

test("M1 CI skips a rejected failed hash and retries a transient Mac refusal", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-mac-ci-"));
  const wrapper = new URL("rust/scripts/paseo-rs-deploy-mac", repoRoot);
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  const live = join(root, "Live.app");
  const candidate = join(root, "Candidate.app");
  const liveBin = join(live, "Contents/Resources/bin/paseo");
  const sandboxHome = join(root, "daemon");
  mkdirSync(join(live, "Contents/Resources/bin"), { recursive: true });
  mkdirSync(join(candidate, "Contents/Resources/bin"), { recursive: true });
  mkdirSync(sandboxHome);
  // This host consumes a prebuilt bundle. Trying to take a build permit would block activation.
  mkdirSync(join(root, ".local/bin"), { recursive: true });
  writeFileSync(join(root, ".local/bin/paseo-build"), "#!/bin/sh\nexit 94\n", { mode: 0o755 });
  writeFileSync(
    liveBin,
    `#!/bin/bash
case "$1 $2 $3" in
  "call rpc.list {}") echo '["daemon.upgrade.start"]' ;;
  "call provider.list {}") echo '[]' ;;
  "cluster get ") echo '{}' ;;
  "--json daemon upgrade")
    printf '%s\\n' "$*" >> "$CI_TEST_CALLS"
    printf '%s\\n' "$CI_TEST_REFUSAL" >&2
    exit 1 ;;
  *) exit 99 ;;
esac
`,
    { mode: 0o755 },
  );
  writeFileSync(
    join(candidate, "Contents/Resources/bin/paseo"),
    "#!/bin/bash\necho 'paseo 0.1.0-123456789'\n",
    { mode: 0o755 },
  );

  const driveCi = `
dscacheutil() { echo 'ip_address: 10.0.0.11'; }
route() { echo 'interface: en0'; }
ipconfig() { echo 10.0.0.12; }
export -f dscacheutil route ipconfig
ssh() {
  case "\${!#}" in
    */sha256) echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ;;
    */bundle.zip) echo fixture ;;
    *) return 99 ;;
  esac
}
shasum() { echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; }
ditto() {
  if [ "$1" = -x ]; then
    mkdir -p "$4"
    cp -R "$CI_TEST_CANDIDATE" "$4/Paseo RS.app"
  else
    cp -R "$1" "$2"
  fi
}
otool() { return 0; }
curl() { return 99; }
jj() { if [ "$3" = log ]; then echo 123456789; fi; }
lipo() { return 0; }
osascript() { echo "Update now"; }
export -f osascript
export -f ssh shasum ditto otool curl jj lipo
bash "$1" m1 run
`;

  try {
    for (const [verdict, reason, attempts] of [
      [
        "skipped",
        `${"W".repeat(350)}\nerror: conflict: this candidate failed before (upg_abc: canary failed); pass force to try it again`,
        1,
      ],
      ["refused", "error: conflict: the canary is enabled on an agent holder home", 2],
    ]) {
      const state = join(root, verdict);
      const calls = join(root, `${verdict}.calls`);
      const env = {
        ...process.env,
        HOME: root,
        CI_TEST_CALLS: calls,
        CI_TEST_CANDIDATE: candidate,
        CI_TEST_REFUSAL: reason,
        PASEO_DEPLOY_APP: live,
        PASEO_DEPLOY_WORK: join(root, `${verdict}-stage`),
        PASEO_RS_HOME: sandboxHome,
        RS_CI_DEPLOY: wrapper.pathname,
        RS_CI_NTFY: "",
        RS_CI_PASEO: liveBin,
        RS_CI_MIN_GAP: "0",
        RS_CI_REPO: root,
        RS_CI_STATE: state,
      };
      for (let tick = 0; tick < 2; tick += 1) {
        const run = spawnSync("bash", ["-c", driveCi, "test", ci.pathname], {
          encoding: "utf8",
          env,
        });
        assert.equal(run.status, 0, run.stderr);
        assert.match(
          readFileSync(join(state, "rs-ci.log"), "utf8"),
          /checking provider CLIs[\s\S]*deploying bundle 123456789/,
        );
        const recorded = readFileSync(join(state, "verdict.123456789"), "utf8");
        assert.equal(recorded.split(" ")[0], verdict, recorded);
      }
      assert.equal(existsSync(join(state, "skipped.123456789")), verdict === "skipped");
      const invocations = readFileSync(calls, "utf8").trim().split("\n");
      assert.equal(invocations.length, attempts);
      assert.ok(invocations.every((invocation) => !invocation.includes("--force")));
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("iFirst uses only A by default and restricts signed archive transfers to the LAN", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ios-lan-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  const signer = new URL("scripts/ci/rs-ios-sign.sh", repoRoot);
  const digest = "a".repeat(64);
  const drive = `
dscacheutil() { echo 'ip_address: 192.168.1.20'; }
route() { echo "interface: $IFACE"; }
ipconfig() { echo 192.168.1.10; }
ssh() {
  echo "$*"
  cat
}
export -f dscacheutil route ipconfig ssh
bash "$1" m1 "$3" "$2"
`;
  const run = (iface, hash, operation = "ios-store") =>
    spawnSync("bash", ["-c", drive, "test", ci.pathname, hash, operation], {
      env: { ...process.env, HOME: root, RS_CI_STATE: root, IFACE: iface },
      encoding: "utf8",
      input: "signed bytes",
    });
  try {
    const ok = run("en0", digest);
    assert.equal(ok.status, 0, ok.stderr);
    assert.match(ok.stdout, /HostKeyAlias=m2.local/);
    assert.match(ok.stdout, /ios-store a{64}\nsigned bytes/);
    assert.doesNotMatch(ok.stdout, / -n |bakery/);
    for (const denied of [run("utun0", digest), run("en0", "bad")]) {
      assert.notEqual(denied.status, 0);
      assert.equal(denied.stdout, "");
    }
    for (const slot of ["A", "B"]) {
      const profile = run("en0", slot, "ios-profile");
      assert.equal(profile.status, 0, profile.stderr);
      assert.match(profile.stdout, new RegExp("export-profile-" + slot.toLowerCase()));
    }
    assert.equal(run("en0", "invalid", "ios-profile").status, 2);
    const home = join(root, ".ios-xfer");
    mkdirSync(home);
    writeFileSync(
      join(home, "PaseoRS-A.app.meta"),
      "slot=A\nrevision=123456789\nbuild_number=19003172\nsha256=" + digest + "\n",
    );
    const preview = spawnSync("bash", [signer.pathname, "123456789", "--dry-run"], {
      env: { ...process.env, HOME: root },
      encoding: "utf8",
    });
    assert.equal(preview.status, 0, preview.stderr);
    assert.match(preview.stdout, /into slot A .* on iFirst only/);
    const bad = spawnSync("bash", [signer.pathname, "ios-store", digest], {
      env: { ...process.env, HOME: root },
      input: "corrupt",
    });
    assert.notEqual(bad.status, 0);
    assert.ok(!existsSync(join(home, "ifirst-a.tgz")));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("M1 iFirst dry-run follows the installed mode unless explicitly overridden", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ios-mode-"));
  const home = join(root, "home");
  const bin = join(home, ".local/bin");
  const agent = join(home, "Library/LaunchAgents");
  const state = join(root, "state");
  const repo = join(root, "repo");
  mkdirSync(bin, { recursive: true });
  mkdirSync(agent, { recursive: true });
  mkdirSync(state);
  mkdirSync(repo);
  writeFileSync(
    join(bin, "paseo-rs-ios-sign"),
    '#!/bin/bash\nif [[ $1 = candidate-slot ]]; then echo B; else echo "$*"; fi\n',
    { mode: 0o755 },
  );
  const jj = join(root, "jj");
  writeFileSync(jj, "#!/bin/bash\nif [[ $* == *' log '* ]]; then echo 123456789; fi\n", {
    mode: 0o755,
  });
  const plistPath = join(agent, "sh.paseo.rs.ci-m1-ios.plist");
  const run = (mode, override) => {
    writeFileSync(
      plistPath,
      `<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>EnvironmentVariables</key><dict><key>RS_CI_IOS_MODE</key><string>${mode}</string></dict></dict></plist>`,
    );
    const env = {
      ...process.env,
      HOME: home,
      PATH: `${bin}:${process.env.PATH}`,
      RS_CI_JJ: jj,
      RS_CI_DEVELOPER_DIR: "/Applications/Xcode.app",
    };
    if (override) env.RS_CI_IOS_MODE = override;
    else delete env.RS_CI_IOS_MODE;
    return spawnSync(
      "bash",
      [new URL("scripts/ci/rs-ios-m1.sh", repoRoot).pathname, repo, state, "--dry-run"],
      { encoding: "utf8", env },
    );
  };
  try {
    const legacy = run("ifirst-a");
    assert.equal(legacy.status, 0, legacy.stderr);
    assert.match(legacy.stdout, /slot A gets build/);
    const ab = run("ab");
    assert.equal(ab.status, 0, ab.stderr);
    assert.match(ab.stdout, /slot B gets build/);
    const override = run("ab", "ifirst-a");
    assert.equal(override.status, 0, override.stderr);
    assert.match(override.stdout, /slot A gets build/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("M1 iFirst installer defaults to AB and retains an explicit launch-agent mode", () => {
  const install = readFileSync(new URL("scripts/ci/install.sh", repoRoot), "utf8");
  const m1 = install.slice(install.indexOf("  m1)"), install.indexOf("  bakery)"));
  assert.match(m1, /if \[\[ \$\{RS_CI_IOS_MODE\+x\} \]\]; then[\s\S]*IOS_MODE=\$RS_CI_IOS_MODE/);
  assert.match(m1, /elif \[\[ -f "\$IOS_PLIST" \]\]; then[\s\S]*get\("RS_CI_IOS_MODE", "ab"\)/);
  assert.match(m1, /else\s+IOS_MODE=ab/);
  assert.match(m1, /"RS_CI_IOS_MODE": ios_mode/);
});

test("M2 renews an iOS profile with a throwaway project and restores it when none appears", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ios-renew-"));
  const signer = new URL("scripts/ci/rs-ios-sign.sh", repoRoot);
  const bin = join(root, "bin");
  const home = join(root, "home");
  const profiles = join(root, "profiles");
  const calls = join(root, "calls");
  mkdirSync(bin);
  mkdirSync(home);
  // Each profile file holds its expiry epoch; the stub finder returns the latest one.
  const finder = join(root, "finder.py");
  writeFileSync(
    finder,
    `import glob, json, os, sys
items = [(int(open(p).read()), p) for p in glob.glob(os.path.join(os.environ["T_PROFILES"], "*.mobileprovision"))]
if not items: sys.exit(1)
e, p = max(items)
print(json.dumps({"uuid": os.path.basename(p).split(".")[0], "expirationEpoch": e, "path": p}))
`,
  );
  writeFileSync(
    join(bin, "xcrun"),
    `#!/bin/bash\necho "xcrun $*" >> "$T_CALLS"\n[ "$T_DEVICE" = up ]\n`,
    { mode: 0o755 },
  );
  // ok: a fresh profile appears; reuse: Xcode succeeds without fetching; none: no Apple ID.
  writeFileSync(
    join(bin, "xcodebuild"),
    `#!/bin/bash
echo "xcodebuild $* pwd=$PWD" >> "$T_CALLS"
grep -q "PRODUCT_BUNDLE_IDENTIFIER = sh.paseo.rs;" R.xcodeproj/project.pbxproj || exit 3
grep -q "DEVELOPMENT_TEAM = 82HNL64J77;" R.xcodeproj/project.pbxproj || exit 3
ls "$T_PROFILES" | grep -q . && { echo "old profile was not moved aside"; exit 4; }
case "$T_ACCOUNT" in
  none) echo "error: No Accounts: Add a new account in Accounts settings."; exit 65 ;;
  ok) echo $(( $(date +%s) + 600000 )) > "$T_PROFILES/fresh.mobileprovision" ;;
esac
echo "BUILD SUCCEEDED"
`,
    { mode: 0o755 },
  );
  const now = Math.floor(Date.now() / 1000);
  const run = (args, device, account, oldExpiry) => {
    rmSync(profiles, { recursive: true, force: true });
    mkdirSync(profiles);
    writeFileSync(join(profiles, "old.mobileprovision"), String(oldExpiry));
    writeFileSync(calls, "");
    return spawnSync("bash", [signer.pathname, "renew-profile", "A", ...args], {
      encoding: "utf8",
      env: {
        ...process.env,
        HOME: home,
        TMPDIR: root,
        PATH: `${bin}:${process.env.PATH}`,
        RS_CI_PROFILE_FINDER: finder,
        T_PROFILES: profiles,
        T_CALLS: calls,
        T_DEVICE: device,
        T_ACCOUNT: account,
      },
    });
  };
  const summary = join(home, ".ios-xfer/profile-renew.log");
  const leftovers = () => readdirSync(root).filter((name) => name.startsWith("paseo-rs-profile."));
  try {
    for (const [args, device, oldExpiry, destination] of [
      [[], "up", now + 3600, "-destination id=00008110-00163D522E13601E"],
      [["--force"], "down", now + 500000, "-destination generic/platform=iOS"],
    ]) {
      const result = run(args, device, "ok", oldExpiry);
      assert.equal(result.status, 0, result.stderr);
      const log = readFileSync(calls, "utf8");
      assert.ok(log.includes(destination), log);
      assert.ok(
        log.includes("-allowProvisioningUpdates -allowProvisioningDeviceRegistration"),
        log,
      );
      assert.deepEqual(readdirSync(profiles), ["fresh.mobileprovision"]);
      assert.match(
        readFileSync(summary, "utf8"),
        /renewed sh\.paseo\.rs: old \(expires \d+\) -> fresh/,
      );
      assert.doesNotMatch(readFileSync(summary, "utf8"), /BUILD SUCCEEDED/);
      assert.match(
        readFileSync(join(home, ".ios-xfer/profile-renew-xcodebuild.log"), "utf8"),
        /BUILD SUCCEEDED/,
      );
      assert.deepEqual(leftovers(), []);
    }
    // The daily check leaves a profile with more than 48 hours alone and says so.
    const idle = run([], "up", "ok", now + 500000);
    assert.equal(idle.status, 0, idle.stderr);
    assert.equal(readFileSync(calls, "utf8"), "");
    assert.deepEqual(readdirSync(profiles), ["old.mobileprovision"]);
    assert.match(readFileSync(summary, "utf8"), /no renewal needed for sh\.paseo\.rs: old expires/);

    // A valid profile with no newer replacement is put back where it was.
    const reused = run(["--force"], "up", "reuse", now + 500000);
    assert.equal(reused.status, 1);
    assert.deepEqual(readdirSync(profiles), ["old.mobileprovision"]);
    assert.match(readFileSync(summary, "utf8"), /renewal of sh\.paseo\.rs FAILED.*restored old/);

    const failed = run([], "down", "none", now + 3600);
    assert.equal(failed.status, 1);
    assert.deepEqual(readdirSync(profiles), ["old.mobileprovision"]);
    assert.match(failed.stderr, /no usable Apple ID.*Settings > Accounts/);
    assert.match(failed.stderr, /could not refresh the profile for sh\.paseo\.rs/);
    assert.deepEqual(leftovers(), []);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("iFirst candidates import the matching M2 profile before signing", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ios-import-"));
  const signer = new URL("scripts/ci/rs-ios-sign.sh", repoRoot);
  const finder = new URL("scripts/ci/find-ios-profile.py", repoRoot);
  const bin = join(root, ".local/bin");
  const xfer = join(root, ".ios-xfer");
  const profiles = join(root, "Library/Developer/Xcode/UserData/Provisioning Profiles");
  const uuid = "00000000-0000-0000-0000-000000000001";
  const target = join(profiles, uuid + ".mobileprovision");
  const identity = "a9993e364706816aba3e25717850c26c9cd0d89d";
  const script = (name, body) =>
    writeFileSync(join(bin, name), "#!/bin/bash\n" + body, { mode: 0o755 });
  try {
    for (const path of [bin, profiles, join(xfer, "ab-slots")])
      mkdirSync(path, { recursive: true });
    script("rs-ci.sh", 'test "$*" = "m1 ios-profile $SLOT" || exit 2\ncat "$HOME/incoming"');
    script(
      "security",
      'if [[ $1 = cms ]]; then cat "$4"; else echo "$RS_CI_IOS_SIGNING_IDENTITY"; fi',
    );
    script("sign-install", 'echo "signing $5"\nexit 44');
    const run = (slot, bundle, cert = "abc", expiry = 300000) => {
      rmSync(target, { force: true });
      writeFileSync(join(xfer, "ab-slots/known-good"), slot === "B" ? "A" : "B");
      writeFileSync(
        join(xfer, `PaseoRS-${slot}.app.meta`),
        `slot=${slot}\nrevision=123456789\nbuild_number=19003172\nsha256=${"a".repeat(64)}\n`,
      );
      writeFileSync(
        join(root, "incoming"),
        execFileSync("python3", [
          "-c",
          `
import datetime, plistlib, sys
plistlib.dump(dict(UUID="${uuid}", TeamIdentifier=["82HNL64J77"],
  ApplicationIdentifierPrefix=["82HNL64J77"], ProvisionedDevices=["00008110-00163D522E13601E"],
  DeveloperCertificates=[b"${cert}"], Entitlements={"application-identifier":"82HNL64J77.${bundle}"},
  ExpirationDate=datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)+datetime.timedelta(seconds=${expiry})),
  sys.stdout.buffer)`,
        ]),
      );
      return spawnSync("bash", [signer.pathname, "candidate", "123456789"], {
        encoding: "utf8",
        env: {
          ...process.env,
          HOME: root,
          PATH: `${bin}:${process.env.PATH}`,
          SLOT: slot,
          RS_CI_PROFILE_FINDER: finder.pathname,
          RS_CI_IOS_SIGNING_IDENTITY: identity,
          RS_CI_SIGN_INSTALL: join(bin, "sign-install"),
        },
      });
    };
    for (const args of [
      ["B", "sh.paseo.rs"],
      ["B", "sh.paseo.rs.b", "bad"],
      ["B", "sh.paseo.rs.b", "abc", 60],
    ]) {
      const denied = run(...args);
      assert.notEqual(denied.status, 0);
      assert.ok(!existsSync(target));
    }
    for (const [slot, bundle] of [
      ["A", "sh.paseo.rs"],
      ["B", "sh.paseo.rs.b"],
    ]) {
      const ok = run(slot, bundle);
      assert.equal(ok.status, 44, ok.stderr);
      assert.equal(ok.stdout.trim(), `signing ${slot}`);
      assert.ok(existsSync(target));
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("M2 checks B even when A has no profile", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-renew-both-"));
  const signer = new URL("scripts/ci/rs-ios-sign.sh", repoRoot);
  try {
    const finder = join(root, "finder.py");
    writeFileSync(
      finder,
      `import json,sys
if sys.argv[sys.argv.index("--bundle-id")+1]!="sh.paseo.rs.b":sys.exit(1)
print(json.dumps({"uuid":"B","expirationEpoch":4102444800}))`,
    );
    const result = spawnSync("bash", [signer.pathname, "renew-profiles", "--dry-run"], {
      env: { ...process.env, HOME: root, RS_CI_PROFILE_FINDER: finder },
      encoding: "utf8",
    });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /no iOS development profile covers sh\.paseo\.rs and iFirst/);
    assert.match(result.stdout, /no renewal needed for sh\.paseo\.rs\.b/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("M2 installs a daily A/B profile check in the Aqua session without --force", () => {
  const plist = readFileSync(
    new URL("scripts/ci/sh.paseo.rs.ios-profile-m2.plist", repoRoot),
    "utf8",
  );
  const args = new Set([...plist.matchAll(/<string>([^<]*)<\/string>/g)].map((match) => match[1]));
  assert.ok(args.has("__HOME__/.local/bin/paseo-rs-ios-sign-m2"));
  assert.ok(args.has("renew-profiles"));
  assert.ok(!plist.includes("--force"));
  assert.match(plist, /<key>LimitLoadToSessionType<\/key><string>Aqua<\/string>/);
  assert.match(plist, /<key>StartCalendarInterval<\/key>\s*<dict>\s*<key>Hour<\/key>/);
  assert.doesNotMatch(plist, /StartInterval|RunAtLoad/);
  const install = readFileSync(new URL("scripts/ci/install.sh", repoRoot), "utf8");
  const m2 = install.slice(install.indexOf("  m2)"), install.indexOf("  m1)"));
  assert.match(m2, /sh\.paseo\.rs\.ios-profile-m2\.plist/);
  assert.match(m2, /launchctl bootstrap "gui\/\$\(id -u\)" "\$PROFILE_PLIST"/);
});

test("M2 CI fetches and reads main from the configured remote", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ci-remote-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  try {
    writeFileSync(join(root, "seen"), "123456789\n");
    const run = spawnSync(
      "bash",
      [
        "-c",
        `
jj() {
  echo "$*" >> "$RS_CI_STATE/calls"
  if [ "$3" = log ]; then echo 123456789; fi
}
export -f jj
bash "$1" m2 run
`,
        "test",
        ci.pathname,
      ],
      {
        encoding: "utf8",
        env: { ...process.env, RS_CI_STATE: root, RS_CI_REMOTE: "origin", RS_CI_REPO: root },
      },
    );
    assert.equal(run.status, 0, run.stderr);
    const calls = readFileSync(join(root, "calls"), "utf8");
    assert.match(calls, /git fetch --remote origin -b main/);
    assert.match(calls, /log -r main@origin/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("Mac update panel counts down and accepts clicks without keyboard focus", () => {
  const source = readFileSync(new URL("scripts/rs-ci.sh", repoRoot), "utf8");
  const script = source.split("<<'JXA'\n")[1].split("\nJXA\n")[0];
  function dialog(button, hiddenAt = -1, cancelAt = -1, locked = false, impact = "impact") {
    let elapsed = 0;
    const labels = [];
    const buttons = [];
    const countdown = {};
    let choose;
    let shown = false;
    let closed = false;
    const views = [];
    const panel = {
      isKeyWindow: false,
      contentView: {
        addSubview(view) {
          views.push(view);
        },
      },
      get occlusionState() {
        return elapsed === hiddenAt ? 0 : 2;
      },
      get orderFrontRegardless() {
        shown = true;
        return true;
      },
      orderOut() {
        closed = true;
      },
    };
    const app = {
      isActive: false,
      setActivationPolicy() {},
      nextEventMatchingMaskUntilDateInModeDequeue() {
        assert.ok(shown);
        assert.ok(elapsed < 18);
        labels.push(countdown.stringValue);
        elapsed++;
        return { isNil: () => elapsed !== 3 || !button };
      },
      sendEvent() {
        choose(buttons.find((control) => control.title === button));
      },
    };
    const $ = {
      NSApplication: { sharedApplication: app },
      NSWindowStyleMaskNonactivatingPanel: 128,
      NSPanel: {
        alloc: {
          initWithContentRectStyleMaskBackingDefer(_, style) {
            assert.ok(style & 128);
            return panel;
          },
        },
      },
      PaseoUpdateActions: { alloc: { init: {} } },
      NSButton: {
        buttonWithTitleTargetAction(title, target, action) {
          assert.equal(action, "choose:");
          const control = { title, target, layer: {} };
          buttons.push(control);
          return control;
        },
      },
      NSTextField: {
        wrappingLabelWithString: (text) => ({ text, intrinsicContentSize: { height: 200 } }),
        labelWithString: () => countdown,
      },
      NSDate: { dateWithTimeIntervalSinceNow: (seconds) => seconds },
      NSMakeRect() {},
      NSFont: { boldSystemFontOfSize: (size) => size },
      NSColor: {
        systemRedColor: "red",
        systemBlueColor: { CGColor: "blue" },
        whiteColor: "white",
      },
      NSWindowOcclusionStateVisible: 2,
      NSFileManager: { defaultManager: { fileExistsAtPath: () => elapsed !== cancelAt } },
      CGMainDisplayID: () => 1,
      CGDisplayIsAsleep: () => false,
      CGSessionCopyCurrentDictionary: () => ({
        kCGSSessionOnConsoleKey: true,
        CGSSessionScreenIsLocked: locked,
      }),
    };
    const answer = runInNewContext(
      script + '\nrun(["old", "new", "notes", impact, "/test/update-countdown"])',
      {
        $,
        impact,
        Date: { now: () => elapsed * 1000 },
        ObjC: {
          import() {},
          castRefToObject: (x) => x,
          deepUnwrap: (x) => x,
          registerSubclass({ methods }) {
            choose = methods["choose:"].implementation;
          },
        },
      },
    );
    assert.equal(panel.becomesKeyOnlyIfNeeded, true);
    assert.ok(closed);
    return { answer, buttons, labels, views };
  }
  const automatic = dialog();
  const update = automatic.buttons.find((control) => control.title === "Update now");
  assert.equal(update.layer.backgroundColor, "blue");
  assert.equal(update.contentTintColor, "white");
  assert.match(automatic.views[0].text, /^Current/);
  const warning =
    "⚠ Agent holder restart required (protocol 13 → 14). Active work may be interrupted.";
  const risky = dialog(
    undefined,
    -1,
    -1,
    false,
    "Daemon updates\n" + warning + "\nTerminals stay open",
  );
  assert.equal(risky.views[0].text, warning);
  assert.equal(risky.views[0].textColor, "red");
  assert.equal(risky.views[0].font, 15);
  assert.doesNotMatch(risky.views[1].text, /restart required/);
  assert.match(risky.views[1].text, /Terminals stay open/);
  assert.deepEqual(risky.labels, automatic.labels);
  assert.equal(dialog(undefined, 4).answer, "Hidden");
  assert.equal(dialog(undefined, -1, -1, true).answer, "Away");
  assert.equal(dialog(undefined, -1, 4).answer, "Cancelled");
  assert.equal(automatic.answer, "Automatic");
  assert.deepEqual(
    automatic.labels.map((label) => Number(label.match(/\d+/)[0])),
    [10, 9, 8, 7, 6, 5, 4, 3, 2, 1],
  );
  assert.equal(dialog("Not now").answer, "Not now");
  assert.equal(dialog("Update now").answer, "Update now");
});

test(
  "Mac update buttons receive native clicks without taking focus",
  { skip: process.platform !== "darwin" },
  () => {
    const source = readFileSync(new URL("scripts/rs-ci.sh", repoRoot), "utf8");
    const script = source.split("<<'JXA'\n")[1].split("\nJXA\n")[0];
    // Keep the test invisible and post only to this process's AppKit event queue.
    const probe = script
      .replace(
        "panel.orderFrontRegardless;",
        `
    panel.alphaValue = 0;
    panel.orderFrontRegardless;
    const point = $.NSMakePoint(Number(args[5]), 28);
    for (const type of [$.NSEventTypeLeftMouseDown, $.NSEventTypeLeftMouseUp]) {
      const event = $.NSEvent.mouseEventWithTypeLocationModifierFlagsTimestampWindowNumberContextEventNumberClickCountPressure(
        type, point, 0, $.NSProcessInfo.processInfo.systemUptime, panel.windowNumber, null, type, 1, 1
      );
      app.postEventAtStart(event, false);
    }
  `,
      )
      .replace(
        "return outcome;",
        'return panel.isKeyWindow || app.isActive ? "Took focus" : outcome;',
      );
    for (const [x, expected] of [
      ["457", "Update now"],
      ["317", "Not now"],
    ]) {
      const result = spawnSync(
        "osascript",
        [
          "-l",
          "JavaScript",
          "-",
          "old",
          "new",
          "notes",
          "⚠ Agent holder restart required.\nDaemon updates",
          "/tmp",
          x,
        ],
        {
          input: probe,
          encoding: "utf8",
          timeout: 5000,
        },
      );
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout.trim(), expected);
    }
  },
);

test("Mac CI builds before it asks, offers that build again after Not now and follows newer revisions", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-mac-prompt-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  const tick = (target, answer, gap = "0") => {
    // The holder upgrade test already passed for this build; it has its own Rust test.
    writeFileSync(join(root, "tested"), `${target} \n`);
    const run = spawnSync(
      "bash",
      [
        "-c",
        `
jj() { echo "$REV"; }
git() {
  case "$*" in
    *123456789:rust/crates/agents/src/runtime/holder.rs) echo 'pub const PROTOCOL: u32 = 13;' ;;
    *987654321:rust/crates/agents/src/runtime/holder.rs) echo 'pub const PROTOCOL: u32 = 14;' ;;
    *:rust/Cargo.toml) echo 'version = "0.2.0"' ;;
    *--format=%cd*) echo 2612181030 ;;
    *abcdef01.."$REV") echo '• Fix reconnects' ;;
  esac
}
dscacheutil() { return 1; }
osascript() { shift 2; [ -d "$HOME/work/stage-$REV" ] || echo "asked before the build" >> "$HOME/prompts"; echo "$*" >> "$HOME/prompts"; if [ "$ANSWER" = "race" ]; then rm "$HOME/update-countdown"; echo Automatic; else echo "$ANSWER"; fi; }
export -f jj git dscacheutil osascript
bash "$1" m2 run
`,
        "test",
        ci.pathname,
      ],
      {
        encoding: "utf8",
        env: {
          ...process.env,
          HOME: root,
          PASEO_RS_HOME: root,
          RS_CI_STATE: root,
          RS_CI_REPO: root,
          RS_CI_PASEO: join(root, "cli"),
          RS_CI_DEPLOY: join(root, "deploy"),
          RS_CI_NTFY: "",
          RS_CI_MIN_GAP: gap,
          REV: target,
          ANSWER: answer,
        },
      },
    );
    assert.equal(run.status, 0, run.stderr);
  };
  try {
    symlinkSync("store", join(root, "agent-store.owner"));
    writeFileSync(
      join(root, "cli"),
      `#!/bin/bash
case "$1 $2" in
  "daemon holder-status") echo 'holder-status {"facts":{"protocol":13}}' ;;
  "--version ") echo "paseo 2612171010-abcdef01" ;;
esac
`,
      {
        mode: 0o755,
      },
    );
    writeFileSync(
      join(root, "deploy"),
      `#!/bin/bash
[ "$1" != --build ] || echo "$2" >> "$HOME/builds"
${buildStub}
[ -d "$1" ] && echo "$1" | sed 's#.*/stage-##; s#/.*##' >> "$HOME/installed"
echo "SKIPPED $REV fixture"
exit 4
`,
      { mode: 0o755 },
    );
    for (const answer of ["Hidden", "Cancelled", "race"]) {
      tick("123456789", answer);
      assert.equal(existsSync(join(root, "installed")), false);
      assert.equal(existsSync(join(root, "remind_at")), false);
    }
    tick("123456789", "Not now");
    assert.equal(existsSync(join(root, "installed")), false);
    const prompts = () => readFileSync(join(root, "prompts"), "utf8");
    const builds = () => readFileSync(join(root, "builds"), "utf8").trim().split("\n");
    assert.deepEqual(builds(), ["123456789"], "every later prompt offers the finished build");
    // Main moved, but the unanswered build is recent: no second build and no prompt yet.
    const beforeGap = prompts();
    tick("987654321", "Update now", "1800");
    assert.deepEqual(builds(), ["123456789"]);
    assert.equal(prompts(), beforeGap);
    assert.match(
      prompts(),
      /^- 2612171010-abcdef01 2612181030-12345678 • Fix reconnects Daemon — Updates/,
    );
    assert.match(prompts(), /Provider holder — Updates when idle/);
    assert.doesNotMatch(prompts(), /⚠/);
    assert.match(prompts(), /New terminals use v0\.2\.0\. Existing shells and jobs keep running/);
    const beforeRetry = prompts();
    tick("123456789", "Not now");
    assert.match(prompts().slice(beforeRetry.length), /2612181030-12345678/);
    tick("987654321", "");
    assert.match(prompts(), /⚠ Agent holder restart required .*13 → 14.*may be interrupted/);
    assert.deepEqual(builds(), ["123456789", "987654321"]);
    assert.ok(!existsSync(join(root, "work/stage-123456789")), "a newer build replaces it");
    tick("aaaaaaaaa", "");
    assert.match(prompts(), /⚠ Agent holder may restart.*compatibility.*unknown/);
    assert.equal(existsSync(join(root, "installed")), false);
    rmSync(join(root, "agent-store.owner"));
    tick("987654321", "Update now");
    assert.match(prompts(), /Agents — The daemon waits for running turns/);
    assert.equal(readFileSync(join(root, "installed"), "utf8"), "987654321\n");
    // Nobody is at a locked or sleeping Mac to see the prompt, so it updates.
    tick("bbbbbbbbb", "Away");
    assert.equal(readFileSync(join(root, "installed"), "utf8"), "987654321\nbbbbbbbbb\n");
    assert.doesNotMatch(prompts(), /asked before the build/);
    assert.ok(!existsSync(join(root, "work/stage-bbbbbbbbb")), "a deployed build is removed");
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("rs-ci reports a failed build with the error from the deploy log", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-rs-ci-build-fail-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  const home = join(root, "home");
  const state = join(root, "state");
  const deploy = join(root, "deploy");
  mkdirSync(join(home, "Applications/Paseo CI.app"), { recursive: true });
  writeFileSync(join(home, "deploy.log"), "error: an older deploy's failure\n");
  // Like rust/scripts/paseo-rs-deploy-*: progress to stderr, build output to the deploy log.
  writeFileSync(
    deploy,
    `#!/bin/bash
echo "deploy $1: building" >&2
{ echo "   Compiling paseo-daemon"; echo "error[E0425]: cannot find value \\\`x\\\` in this scope"; echo "error: could not compile \\\`paseo-daemon\\\`"; } >> "$PASEO_RS_HOME/deploy.log"
exit 101
`,
    { mode: 0o755 },
  );
  const driveCi = `
git() { return 0; }
jj() { echo 123456789; }
dscacheutil() { return 1; }
open() { echo "$3" >> "$HOME/alerts"; return 1; }
curl() { echo "$*" >> "$HOME/push"; }
osascript() { echo "Update now"; }
export -f osascript
export -f git jj dscacheutil open curl
bash "$1" "$2" run
`;
  try {
    for (const role of ["bakery", "m2"]) {
      const dir = join(state, role);
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, "fails"), "2\n");
      const run = spawnSync("bash", ["-c", driveCi, "test", ci.pathname, role], {
        encoding: "utf8",
        env: {
          ...process.env,
          PASEO_RS_HOME: home,
          RS_CI_DEPLOY: deploy,
          HOME: home,
          RS_CI_NTFY: "fixture",
          RS_CI_PASEO: "/bin/false",
          RS_CI_REPO: root,
          RS_CI_STATE: dir,
        },
      });
      assert.equal(run.status, 1, run.stderr);
      const recorded = readFileSync(join(dir, "verdict.123456789"), "utf8");
      assert.match(recorded, /^build-failed /);
      assert.match(recorded, /error\[E0425\]: cannot find value `x` in this scope/);
      assert.doesNotMatch(recorded, /older deploy/);
      assert.doesNotMatch(recorded, /deploy wrapper failed/);
      assert.ok(existsSync(join(dir, "paused")));
      assert.equal(existsSync(join(home, "alerts")), role === "m2");
    }
    assert.equal(
      readFileSync(join(home, "alerts"), "utf8").trim(),
      "RS_CI_ALERT=m2: Deployments paused after 3 failures. Build failed (123456789)",
    );
    assert.equal(readFileSync(join(home, "push"), "utf8").trim().split("\n").length, 4);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("rs-ci retries a commit whose build ran out of disk", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-rs-ci-disk-full-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot).pathname;
  const deploy = join(root, "deploy");
  mkdirSync(join(root, "Applications/Paseo CI.app"), { recursive: true });
  writeFileSync(
    deploy,
    `#!/bin/bash
echo "$*" >> "$HOME/builds"
echo "npm warn tar TAR_ENTRY_ERROR ENOSPC: no space left on device, write" >> "$PASEO_RS_HOME/deploy.log"
exit 1
`,
    { mode: 0o755 },
  );
  const driveCi = `
git() { return 0; }
jj() { echo 123456789; }
dscacheutil() { return 1; }
open() { return 1; }
curl() { echo "$*" >> "$HOME/push"; }
osascript() { echo "Update now"; }
export -f git jj dscacheutil open curl osascript
bash "$1" "$2" run
`;
  const lines = (path) => (existsSync(path) ? readFileSync(path, "utf8").trim().split("\n") : []);
  try {
    for (const role of ["bakery", "m2"]) {
      const state = join(root, role);
      mkdirSync(state);
      writeFileSync(join(state, "fails"), "2\n");
      rmSync(join(root, "builds"), { force: true });
      rmSync(join(root, "push"), { force: true });
      const tick = (gap) =>
        spawnSync("bash", ["-c", driveCi, "test", ci, role], {
          encoding: "utf8",
          env: {
            ...process.env,
            HOME: root,
            PASEO_RS_HOME: root,
            RS_CI_DEPLOY: deploy,
            RS_CI_MIN_GAP: gap,
            RS_CI_NTFY: "fixture",
            RS_CI_PASEO: "/bin/false",
            RS_CI_REPO: root,
            RS_CI_STATE: state,
          },
        });
      assert.equal(tick("1800").status, 1);
      assert.match(readFileSync(join(state, "verdict.123456789"), "utf8"), /^no-space /);
      assert.deepEqual(lines(join(state, "skipped")), []);
      assert.deepEqual(lines(join(state, "fails")), ["2"]);
      assert.equal(existsSync(join(state, "paused")), false);
      assert.equal(tick("1800").status, 0, "waits for the gap");
      assert.equal(lines(join(root, "builds")).length, 1);
      assert.equal(tick("0").status, 1);
      assert.equal(lines(join(root, "builds")).length, 2, "tries the same commit again");
      assert.equal(lines(join(root, "push")).length, 1, "one alert per commit");
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("rs-ci updates enabled installed providers before it deploys and tolerates an offline updater", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ci-providers-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  const cli = join(root, "live paseo");
  const calls = join(root, "calls");
  const deploy = join(root, "deploy");
  try {
    writeFileSync(
      cli,
      `#!/bin/bash
case "$2" in
  provider.list)
    echo '[{"id":"disabled","enabled":false},{"id":"absent","enabled":true},{"id":"manual","enabled":true},{"id":"claude","enabled":true},{"id":"codex","enabled":true}]' ;;
  provider.installation.inspect.request)
    case "$3" in
      *manual*) echo '{"can_update":false,"inspection":{"status":"installed"}}' ;;
      *absent*) echo '{"can_update":true,"inspection":{"status":"not_installed"}}' ;;
      *codex*true*) if grep -q codex "$CALLS" 2>/dev/null; then echo '{"can_update":true,"inspection":{"status":"installed","version":"2"}}'; exit; fi; echo '{"can_update":true,"inspection":{"status":"installed","version":"1"}}' ;;
      *) echo '{"can_update":true,"inspection":{"status":"installed","version":"1"}}' ;;
    esac ;;
  provider.installation.update.request)
    echo "$3" >>"$CALLS"
    case "$3" in *claude*) exit 1 ;; esac
    echo '{}' ;;
  *) exit 1 ;;
esac
`,
      { mode: 0o755 },
    );
    writeFileSync(
      deploy,
      `#!/bin/bash
[ "$1" != --build ] || echo build >> "$CALLS"
${buildStub}
echo deploy >> "$CALLS"
echo "SKIPPED 123456789 fixture"
exit 4
`,
      { mode: 0o755 },
    );
    for (const role of ["bakery", "m2"]) {
      const state = join(root, role);
      writeFileSync(calls, "");
      for (let tick = 0; tick < 2; tick += 1) {
        const run = spawnSync(
          "bash",
          [
            "-c",
            `
git() { return 0; }
jj() { echo 123456789; }
ssh() { return 1; }
osascript() { echo "Update now"; }
export -f osascript
export -f git jj ssh
bash "$1" "$2" run
`,
            "test",
            ci.pathname,
            role,
          ],
          {
            encoding: "utf8",
            env: {
              ...process.env,
              HOME: root,
              PASEO_RS_HOME: root,
              RS_CI_STATE: state,
              RS_CI_PASEO: cli,
              RS_CI_DEPLOY: deploy,
              RS_CI_REPO: root,
              RS_CI_NTFY: "",
              CALLS: calls,
            },
          },
        );
        assert.equal(run.status, 0, run.stderr);
      }
      assert.deepEqual(
        readFileSync(calls, "utf8")
          .trim()
          .split("\n")
          .map((line) => (line.startsWith("{") ? JSON.parse(line).provider : line)),
        // The M2 builds before its prompt, and only an accepted update touches the providers.
        role === "m2" ? ["build", "claude", "codex", "deploy"] : ["claude", "codex", "deploy"],
      );
      const log = readFileSync(join(state, "rs-ci.log"), "utf8");
      assert.match(log, /claude.*update failed/);
      assert.match(log, /codex.*1 -> 2/);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("Mac CI shares verified bundles and M1 waits for M2 without building locally", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-mac-share-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot);
  const revision = "123456789";
  const deploy = join(root, "deploy");
  const app = join(root, "Paseo RS.app");
  const bin = join(app, "Contents/Resources/bin");
  mkdirSync(bin, { recursive: true });
  writeFileSync(join(bin, "paseo"), '#!/bin/bash\necho "paseo 2612151700-12345678"\n', {
    mode: 0o755,
  });
  writeFileSync(
    deploy,
    `#!/bin/bash
echo "$*" >> "$HOME/calls"
${buildStub}
echo 'ATTEMPT upg_abcd fixture'
`,
    { mode: 0o755 },
  );
  const drive = `
git() { return 0; }
jj() { if [ "$3" = log ]; then echo 123456789; fi; }
dscacheutil() { echo 'ip_address: 10.0.0.11'; }
route() { echo 'interface: en0'; if [ "$ROUTED" = 1 ]; then echo 'flags: <UP,GATEWAY>'; fi; }
ipconfig() { echo 10.0.0.12; }
export -f dscacheutil route ipconfig
ssh() {
  echo "$*" >> "$HOME/ssh"
  case "$*" in
    *"m1.local cat "*) HOME="$ROOT/first" bash -c "\${!#}" ;;
    *"m2.local cat "*) HOME="$ROOT/fallback" bash -c "\${!#}" ;;
    *) return 99 ;;
  esac
}
ditto() {
  if [ "$1" = -x ]; then
    mkdir -p "$4"
    cp -R "$PASEO_DEPLOY_APP" "$4/"
    if [ "$BAD_LABEL" = 1 ]; then echo 'echo paseo 2612151700-ffffffff' > "$4/Paseo RS.app/Contents/Resources/bin/paseo"; fi
  else
    echo archive > "\${!#}"
  fi
}
otool() { echo "paseo:"; }
lipo() { return 0; }
osascript() { echo "Update now"; }
export -f osascript
export -f git jj ssh ditto otool lipo
bash "$1" "$2" run
`;
  const tick = (role, name) => {
    const home = join(root, name);
    mkdirSync(join(home, ".paseo-rs/upgrade"), { recursive: true });
    writeFileSync(
      join(home, ".paseo-rs/upgrade/history.jsonl"),
      '{"attempt":"upg_abcd","outcome":"pass"}\n',
    );
    const run = spawnSync("bash", ["-c", drive, "test", ci.pathname, role], {
      encoding: "utf8",
      timeout: 15000,
      env: {
        ...process.env,
        HOME: home,
        BAD_LABEL: name.startsWith("wrong") ? "1" : "0",
        ROOT: root,
        ROUTED: name === "routed" ? "1" : "0",
        PASEO_RS_HOME: home,
        PASEO_DEPLOY_APP: app,
        RS_CI_REPO: root,
        RS_CI_STATE: join(home, "ci"),
        RS_CI_DEPLOY: deploy,
        RS_CI_PASEO: "/bin/false",
        RS_CI_FETCH_TRIES: "1",
        RS_CI_NTFY: "",
      },
    });
    assert.equal(run.status, 0, run.stderr);
    const calls = join(home, "calls");
    return existsSync(calls) ? readFileSync(calls, "utf8").trim() : "";
  };
  try {
    const builtLocally = /^--build 123456789\n\S+\/work\/stage-123456789\/Paseo RS\.app$/;
    assert.equal(tick("m1", "receiver"), "");
    assert.equal(tick("m1", "receiver"), "");
    // Simulate a previously cached archive on the peer for the M2 pull checks.
    assert.match(tick("m2", "first"), builtLocally);
    const bundles = join(root, "first", ".paseo-rs/ci/mac-bundles");
    assert.match(tick("m2", "routed"), builtLocally);
    assert.ok(!existsSync(join(root, "routed", "ssh")));
    const state = join(root, "second", "ci");
    mkdirSync(join(state, "pull-aaaaaaaaa/x"), { recursive: true });
    mkdirSync(join(state, "lock"));
    writeFileSync(join(state, "lock/pid"), String(process.pid));
    assert.equal(tick("m2", "second"), "");
    assert.ok(existsSync(join(state, "pull-aaaaaaaaa")), "a run in progress keeps its bundle");
    rmSync(join(state, "lock"), { recursive: true });
    assert.match(tick("m2", "second"), /pull-123456789\/x\/Paseo RS\.app$/);
    assert.ok(!existsSync(join(state, "pull-aaaaaaaaa")), "the next run removes leftovers");
    const calls = readFileSync(join(root, "second", "ssh"), "utf8");
    assert.match(calls, /-F \/dev\/null -b 10\.0\.0\.12 -o HostName=10\.0\.0\.11/);
    assert.doesNotMatch(calls, /bakery|latest/);
    tick("m2", "second");
    assert.doesNotMatch(
      readFileSync(join(root, "second", "ssh"), "utf8"),
      /-L |ExitOnForwardFailure/,
    );
    assert.ok(!existsSync(join(root, "second", ".paseo-rs/ci/mac-bundles")));
    assert.match(tick("m2", "wrong"), builtLocally);
    writeFileSync(join(bundles, revision, "bundle.zip"), "corrupt");
    assert.match(tick("m2", "fallback"), builtLocally);
    assert.equal(tick("m1", "wrong-m1"), "");
    assert.match(tick("m1", "receiver"), /pull-123456789\/x\/Paseo RS\.app$/);
    writeFileSync(
      join(root, "fallback", ".paseo-rs/ci/mac-bundles", revision, "bundle.zip"),
      "corrupt",
    );
    assert.equal(tick("m1", "corrupt-m1"), "");
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("rs-ci keeps a separate operator verdict and skips the daemon's ntfy destination", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ntfy-"));
  const cli = join(root, "paseo");
  try {
    writeFileSync(
      cli,
      `#!/bin/bash
if [ "$2" = notify.config.get ]; then echo "$NOTIFY_CONFIG"; fi
if [ "$1" = cluster ]; then echo '{"ntfy_topic":"legacy"}'; fi
`,
      { mode: 0o755 },
    );
    const current = {
      enabled: true,
      upgrade_verdicts: true,
      subscribe_url: "https://ntfy.sh/phone",
    };
    const disabled = { ...current, enabled: false };
    const old = { enabled: true, subscribe_url: "https://ntfy.sh/phone" };
    for (const [topic, cfg] of [
      ["", current],
      ["phone", current],
      ["operator", current],
      ["", disabled],
      ["operator", disabled],
      ["", old],
      ["phone", old],
    ]) {
      const run = spawnSync(
        "bash",
        [
          "-c",
          `
curl() { echo "$*" >> "$HOME/posts"; }
export -f curl
bash "$1" bakery rollback
`,
          "test",
          new URL("scripts/rs-ci.sh", repoRoot).pathname,
        ],
        {
          env: {
            ...process.env,
            HOME: root,
            RS_CI_PASEO: cli,
            RS_CI_NTFY: topic,
            NOTIFY_CONFIG: JSON.stringify(cfg),
            RS_CI_STATE: root,
          },
          encoding: "utf8",
        },
      );
      assert.equal(run.status, 0, run.stderr);
    }
    const posts = readFileSync(join(root, "posts"), "utf8").trim().split("\n");
    assert.deepEqual(
      posts.map((line) => line.split("/").at(-1)),
      ["operator", "operator", "legacy", "phone"],
    );
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

// A repository with one commit per change, for CI's "does this host need it" checks.
function changeRepo(root) {
  const repo = join(root, "repo");
  const git = (...args) =>
    execFileSync("git", ["-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", ...args], {
      encoding: "utf8",
    }).trim();
  mkdirSync(repo, { recursive: true });
  git("init", "-q", "-b", "main");
  git("remote", "add", "fork", repo);
  const commit = (files) => {
    for (const [path, text] of Object.entries(files)) {
      mkdirSync(join(repo, path, ".."), { recursive: true });
      writeFileSync(join(repo, path), text);
    }
    git("add", "-A");
    git("commit", "-q", "-m", "change");
    return git("rev-parse", "--short=9", "HEAD");
  };
  return { repo, commit };
}

test("rs-ci maps each change to the builds that ship it", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ci-affected-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot).pathname;
  const rust = (linux, unit, shared = "1") => `pub fn shared() -> u8 {
    ${shared}
}

#[cfg(target_os = "linux")]
fn only_linux() -> u8 {
    ${linux}
}

#[cfg(test)]
mod tests {
    #[test]
    fn unit() {
        ${unit}
    }
}
`;
  const source = "rust/crates/daemon/src/lib.rs";
  try {
    const { repo, commit } = changeRepo(root);
    const affected = (surface, from, to) =>
      spawnSync("bash", [ci, "m2", "affected", surface, from, to], {
        encoding: "utf8",
        env: { ...process.env, HOME: root, RS_CI_REPO: repo, RS_CI_STATE: join(root, "state") },
      }).status;
    let from = commit({ [source]: rust("1", "assert!(true);") });
    for (const [files, expected] of [
      [{ [source]: rust("1", "assert!(1 == 1);") }, []],
      [{ [source]: rust("2", "assert!(1 == 1);") }, ["linux"]],
      [{ [source]: rust("2", "assert!(1 == 1);", "2") }, ["linux", "mac"]],
      [{ "rust/crates/daemon/tests/cli.rs": "x" }, []],
      [{ "docs/a.md": "x", "packages/app/src/a.test.ts": "x", "scripts/rs-ci.sh": "x" }, []],
      [
        {
          "packages/app/vitest.config.ts": "x",
          "packages/app/playwright.profile.config.ts": "x",
          "rust/app-adapter/vitest.config.ts": "x",
        },
        [],
      ],
      [
        { "packages/app/vitest.config.ts": "y", "packages/app/src/b.tsx": "x" },
        ["web", "mac", "ios"],
      ],
      [{ "packages/app/metro.config.ts": "x" }, ["web", "mac", "ios"]],
      [{ "packages/app/src/a.tsx": "x" }, ["web", "mac", "ios"]],
      [{ "packages/app/src/a.native.tsx": "x" }, ["ios"]],
      [{ "packages/app/src/a.electron.tsx": "x" }, ["mac"]],
      [{ "packages/desktop/src/main.ts": "x" }, ["mac"]],
      [{ "rust/crates/lan/src/lib.rs": "x" }, ["linux", "mac", "ios"]],
      [{ "something-new/file": "x" }, ["linux", "web", "mac", "ios"]],
    ]) {
      const to = commit(files);
      const got = ["linux", "web", "mac", "ios"].filter((surface) => {
        const status = affected(surface, from, to);
        assert.ok(status === 0 || status === 10, `${surface}: ${status}`);
        return status === 0;
      });
      assert.deepEqual(got, expected, Object.keys(files).join(" "));
      from = to;
    }
    assert.notEqual(affected("linux", "deadbeef0", from), 10);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("rs-ci skips a main that changes nothing the host ships, and deploys app changes alone on Linux", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ci-relevant-"));
  const ci = new URL("scripts/rs-ci.sh", repoRoot).pathname;
  try {
    const { repo, commit } = changeRepo(root);
    const base = commit({ "rust/crates/daemon/src/lib.rs": "a", "packages/app/src/a.ts": "a" });
    const testsOnly = commit({ "rust/crates/daemon/tests/cli.rs": "b" });
    const app = commit({ "packages/app/src/a.ts": "b" });
    const daemon = commit({ "rust/crates/daemon/src/lib.rs": "b" });
    const afterDaemon = commit({ "docs/a.md": "b" });
    const cli = join(root, "cli");
    const deploy = join(root, "deploy");
    writeFileSync(
      cli,
      `#!/bin/bash\n[ "$1" != --version ] || echo "paseo 2612171010-$INSTALLED"\n`,
      {
        mode: 0o755,
      },
    );
    // Uses RS_CI_PHASE like the real wrapper. A full deploy stops at the build.
    writeFileSync(
      deploy,
      '#!/bin/bash\n: "$RS_CI_PHASE"\necho "$*" >> "$CALLS"\n[ "$1" = --web ]\n',
      {
        mode: 0o755,
      },
    );
    let runs = 0;
    const deployed = (role, target, { installed = base, web = base } = {}) => {
      const home = join(root, `home-${(runs += 1)}`);
      const calls = join(home, "calls");
      mkdirSync(join(home, "web"), { recursive: true });
      mkdirSync(join(home, "Applications/Paseo CI.app"), { recursive: true });
      writeFileSync(
        join(home, "web/build-label.js"),
        `window.__PASEO_BUILD__={"snapshotRevision":"${web}","snapshotStamp":"2612171010","iosSlot":""};\n`,
      );
      spawnSync(
        "bash",
        [
          "-c",
          `jj() { echo "$REV"; }
dscacheutil() { return 1; }
osascript() { echo "Update now"; }
open() { :; }
curl() { :; }
export -f jj dscacheutil osascript open curl
bash "$1" "$2" run`,
          "test",
          ci,
          role,
        ],
        {
          encoding: "utf8",
          env: {
            ...process.env,
            HOME: home,
            PASEO_RS_HOME: home,
            RS_CI_STATE: join(home, "state"),
            RS_CI_REPO: repo,
            RS_CI_REMOTE: "fork",
            RS_CI_PASEO: cli,
            RS_CI_DEPLOY: deploy,
            RS_CI_NTFY: "",
            CALLS: calls,
            INSTALLED: installed.slice(0, 8),
            REV: target,
          },
        },
      );
      assert.equal(readFileSync(join(home, "state/seen"), "utf8").trim(), target);
      return existsSync(calls) ? readFileSync(calls, "utf8").trim() : "";
    };
    assert.equal(deployed("bakery", testsOnly), "");
    assert.equal(deployed("m2", testsOnly), "");
    assert.equal(deployed("bakery", app), `--web ${app}`);
    assert.equal(deployed("m2", app), `--build ${app}`);
    // The daemon stays on the base build after a web-only deploy, so compare the web app's own label.
    assert.equal(deployed("bakery", app, { web: app }), "");
    // A docs commit on top of an undeployed daemon change still brings that change in.
    assert.equal(deployed("bakery", afterDaemon), afterDaemon);
    assert.equal(deployed("bakery", afterDaemon, { installed: daemon, web: daemon }), "");
    // An installed build this repository does not know is no reason to skip.
    assert.equal(deployed("bakery", testsOnly, { installed: "deadbeef0" }), testsOnly);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("M1 keeps the iOS build it has when main changes nothing in the app", () => {
  const root = mkdtempSync(join(tmpdir(), "paseo-ios-relevant-"));
  const bin = join(root, ".local/bin");
  const xfer = join(root, ".ios-xfer");
  mkdirSync(bin, { recursive: true });
  mkdirSync(xfer);
  // The script puts ~/.cargo/bin first on PATH, so its plain `jj` calls find this one too.
  mkdirSync(join(root, ".cargo/bin"), { recursive: true });
  const jj = join(root, ".cargo/bin/jj");
  try {
    const { repo, commit } = changeRepo(root);
    const built = commit({ "packages/app/src/a.ts": "a" });
    const daemon = commit({ "rust/crates/daemon/src/lib.rs": "b" });
    const app = commit({ "packages/app/src/a.ts": "b" });
    copyFileSync(new URL("scripts/rs-ci.sh", repoRoot), join(bin, "rs-ci.sh"));
    chmodSync(join(bin, "rs-ci.sh"), 0o755);
    writeFileSync(
      join(bin, "paseo-rs-ios-sign"),
      `#!/bin/bash
case "$1" in
  candidate-slot) echo B ;;
  status) printf 'known-good: A\\nslot A (sh.paseo.rs): %s (build 1)\\nslot B (sh.paseo.rs.b): empty (build unknown)\\n' "$GOOD" ;;
  *) echo "signed $*" ;;
esac
`,
      { mode: 0o755 },
    );
    writeFileSync(
      jj,
      `#!/bin/bash\nif [ "$1 $2" = "git clone" ]; then exit 9; fi\nif [[ $* == *' log '* ]]; then echo "$REV"; fi\n`,
      { mode: 0o755 },
    );
    const archive = join(xfer, "PaseoRS-B.app.tgz");
    writeFileSync(archive, "archive");
    const sha = createHash("sha256").update("archive").digest("hex");
    const tick = (revision, archived, good) => {
      writeFileSync(
        join(xfer, "PaseoRS-B.app.meta"),
        `slot=B\nrevision=${archived}\nbuild_number=19003000\nsha256=${sha}\n`,
      );
      return spawnSync(
        "bash",
        [new URL("scripts/ci/rs-ios-m1.sh", repoRoot).pathname, repo, join(root, "state")],
        {
          encoding: "utf8",
          env: {
            ...process.env,
            HOME: root,
            RS_CI_DEVELOPER_DIR: "/x",
            RS_CI_IOS_MODE: "ab",
            RS_CI_JJ: jj,
            GOOD: good,
            REV: revision,
          },
        },
      ).stdout;
    };
    // The archive on hand still goes to the signer, which retries an install the phone missed.
    assert.match(tick(daemon, built, "123456789"), new RegExp(`signed candidate ${built}`));
    assert.match(tick(daemon, "123456789", built), /known-good .*; not building/);
    assert.match(tick(app, built, "123456789"), new RegExp(`building unsigned .* ${app}`));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
