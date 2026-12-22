import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import pino from "pino";
import { z } from "zod";
import { writeJsonFileAtomic } from "../../../atomic-file.js";
import type {
  AgentModelDefinition,
  AgentSelectOption,
  ProviderCatalog,
} from "../../agent-sdk-types.js";
import { ClaudeAgentClient } from "./agent.js";
import {
  type ClaudeDiscoveryResult,
  discoverClaudeModels,
  parseClaudeInitializationResult,
  removeAbandonedClaudeDiscoveryDirs,
  waitForExitingClaudeModelDiscoveries,
} from "./model-discovery.js";
import { findClaudeManifestEntry, isListedClaudeModel } from "./model-manifest.js";
import { resolveClaudeCatalogRuntimeModelId } from "./models.js";
import { claudeConfigDir } from "./project-dir.js";

type DiscoverModels = typeof discoverClaudeModels;
type CatalogClient = Pick<
  ClaudeAgentClient,
  | "createSession"
  | "resumeSession"
  | "fetchCatalog"
  | "getCatalogBinaryFingerprint"
  | "resolveConfiguredModel"
  | "shutdown"
>;

interface ClaudeWorkerCatalogOptions {
  /** Where discovered models are kept for later workers. Nothing is kept without it. */
  file?: string;
  discover?: DiscoverModels;
  createClient?: (discoverModels: DiscoverModels) => CatalogClient;
}

interface FetchedCatalog {
  catalog: ProviderCatalog;
  discovery: ClaudeDiscoveryResult;
}

const MODEL_ALIASES = ["default", "opus", "sonnet", "haiku"] as const;
const DEFAULT_THINKING = { id: "default", label: "Default" };
const FETCH_OPTIONS = { scope: "global", force: true } as const;
const NO_DISCOVERY: ClaudeDiscoveryResult = { models: [] };
// The account's models can change without the binary or settings.json changing.
const SAVED_CATALOG_MAX_AGE_MS = 24 * 60 * 60_000;
// Claude Code exits about 50 ms after its input ends, unless it is refreshing a login.
const PROBE_EXIT_WAIT_MS = 5_000;

const savedSchema = z.object({
  savedAt: z.number(),
  fingerprint: z.string(),
  initialization: z.unknown(),
});

/** One file for each Claude configuration, since each can offer other models. */
export function defaultClaudeCatalogFile(env: NodeJS.ProcessEnv = process.env): string {
  const settings = Object.entries(env)
    .filter(([name]) => /^(ANTHROPIC_(BASE_URL|.*MODEL.*)|CLAUDE_CODE_USE_.*)$/.test(name))
    .sort(([left], [right]) => (left < right ? -1 : 1));
  const key = createHash("sha256")
    .update(JSON.stringify([claudeConfigDir(env), settings]))
    .digest("hex")
    .slice(0, 16);
  const cache = env.XDG_CACHE_HOME || path.join(homedir(), ".cache");
  return path.join(cache, "paseo-rs", `claude-models-${key}.json`);
}

/**
 * Claude's model catalog for one worker. ClaudeAgentClient makes every decision about it, and
 * this class picks what the client discovers from: Claude Code itself for a catalog probe, or
 * what an earlier worker discovered for a session, which must open without waiting.
 */
export class ClaudeWorkerCatalog {
  readonly client: CatalogClient;
  private readonly file: string | undefined;
  private readonly discover: DiscoverModels;
  private readonly closing = new AbortController();
  private models: readonly AgentModelDefinition[] = [];
  // What Claude Code resolves its aliases to, such as "opus".
  private targets: ReadonlyMap<string, string> = new Map();
  private saved: ClaudeDiscoveryResult | undefined;
  private live = false;
  private running: Promise<ClaudeDiscoveryResult> | undefined;
  private discovery = NO_DISCOVERY;
  /** True until this worker has a catalog that matches the installed Claude Code. */
  outdated = true;

  constructor(options: ClaudeWorkerCatalogOptions = {}) {
    this.file = options.file;
    this.discover = options.discover ?? discoverClaudeModels;
    const discoverModels: DiscoverModels = async (input) => {
      this.running = this.live ? this.discover(input) : Promise.resolve(this.saved ?? NO_DISCOVERY);
      this.discovery = await this.running;
      return this.discovery;
    };
    this.client =
      options.createClient?.(discoverModels) ??
      new ClaudeAgentClient({ logger: pino({ level: "silent" }), discoverModels });
  }

  /** A probe reports what Claude Code offers now. A session takes the saved catalog. */
  async open(probe: boolean): Promise<void> {
    await this.readSaved();
    if (probe) {
      const fetched = await this.fetchLive();
      await waitForExitingClaudeModelDiscoveries(PROBE_EXIT_WAIT_MS);
      // As the TS snapshot manager, keep the last discovered catalog over a failed refresh.
      if (!fetched.catalog.incomplete || !this.saved) return this.publish(fetched);
    }
    this.publish(await this.fetch(false));
  }

  /** Discovers again for a running session. False when the current catalog stays. */
  async refresh(): Promise<boolean> {
    const fetched = await this.fetchLive();
    if (fetched.catalog.incomplete) return false;
    this.publish(fetched);
    return true;
  }

  availableModels() {
    const listed = this.models.map((model) => ({
      _meta: thinkingMeta(model.thinkingOptions ?? [], model.defaultThinkingOptionId),
      modelId: model.id,
      name: model.label,
      description: model.description,
    }));
    const aliases = MODEL_ALIASES.filter(
      (alias) => !this.models.some((model) => model.id === alias),
    ).map((alias) => {
      const levels = this.thinkingOptions(alias);
      return {
        _meta: thinkingMeta(
          levels.length > 0 ? [DEFAULT_THINKING, ...levels] : [],
          DEFAULT_THINKING.id,
        ),
        modelId: alias,
        name: alias,
        description: undefined,
      };
    });
    return [...listed, ...aliases];
  }

  /** Null is Claude Code's default model. */
  thinkingOptions(selected: string | null | undefined): readonly AgentSelectOption[] {
    const id = selected ?? "default";
    const target = this.targets.get(id) ?? id;
    // As in the TS catalog, a gateway's "provider/claude-..." model is not the first-party one.
    const prefixed = isListedClaudeModel(target) && !findClaudeManifestEntry(target);
    const known = prefixed ? target : resolveClaudeCatalogRuntimeModelId(target, this.models);
    const model =
      this.models.find((candidate) => candidate.id === known) ??
      (id === "default" ? this.models.find((candidate) => candidate.isDefault) : undefined);
    if (model) return model.thinkingOptions ?? [];
    const custom = { provider: "claude", id: target, label: target } as const;
    return this.client.resolveConfiguredModel(custom, this.models).thinkingOptions ?? [];
  }

  async close(): Promise<void> {
    this.closing.abort(new Error("Claude worker closed"));
    // An aborted discovery hands its process over as it settles. Then it can be killed.
    await this.running?.catch(() => undefined);
    await this.client.shutdown();
  }

  private async fetchLive(): Promise<FetchedCatalog> {
    void removeAbandonedClaudeDiscoveryDirs();
    // Read first, so an update during discovery leaves the saved catalog outdated.
    const fingerprint = await this.client.getCatalogBinaryFingerprint().catch(() => "");
    const fetched = await this.fetch(true);
    if (!fetched.catalog.incomplete) {
      this.outdated = false;
      await this.save(fetched.discovery, fingerprint).catch(() => undefined);
    }
    return fetched;
  }

  // With a refresh context the client changes nothing until onPublished.
  private async fetch(live: boolean): Promise<FetchedCatalog> {
    this.live = live;
    this.discovery = NO_DISCOVERY;
    const catalog = await this.client.fetchCatalog(FETCH_OPTIONS, {
      signal: this.closing.signal,
      runActivity: (_name, operation) => operation(),
    });
    return { catalog, discovery: this.discovery };
  }

  private publish({ catalog, discovery }: FetchedCatalog): void {
    catalog.onPublished?.();
    this.models = catalog.models;
    this.targets = new Map(
      discovery.models.flatMap(({ value, resolvedModel }) =>
        resolvedModel ? [[value, resolvedModel] as const] : [],
      ),
    );
  }

  private async readSaved(): Promise<void> {
    if (!this.file) return;
    try {
      const { savedAt, fingerprint, initialization } = savedSchema.parse(
        JSON.parse(await readFile(this.file, "utf8")),
      );
      const discovery = parseClaudeInitializationResult(initialization);
      if (discovery.models.length === 0) return;
      const current = fingerprint === (await this.client.getCatalogBinaryFingerprint());
      this.outdated = !current || Date.now() - savedAt > SAVED_CATALOG_MAX_AGE_MS;
      // Another binary can report another version, which the client then reads itself.
      this.saved = current ? discovery : { ...discovery, claudeCodeVersion: undefined };
    } catch {
      // Missing or unreadable: the client falls back to the manifest.
    }
  }

  private async save(discovery: ClaudeDiscoveryResult, fingerprint: string): Promise<void> {
    if (!this.file) return;
    // In Claude Code's own shape, so reading it back goes through the same parser.
    await writeJsonFileAtomic(this.file, {
      savedAt: Date.now(),
      fingerprint,
      initialization: {
        models: discovery.models,
        claude_code_version: discovery.claudeCodeVersion,
        account: { apiProvider: discovery.apiProvider },
        fast_mode_disabled_reason: discovery.fastModeDisabledReason,
      },
    });
  }
}

function thinkingMeta(options: readonly AgentSelectOption[], defaultId: string | undefined) {
  return options.length > 0
    ? { reasoningEfforts: options, reasoningEffort: defaultId }
    : { supportsReasoningEffort: false };
}
