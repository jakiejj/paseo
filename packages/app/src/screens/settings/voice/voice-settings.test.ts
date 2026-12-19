import { describe, expect, it } from "vitest";
import type { LocalSpeechModel } from "@getpaseo/protocol/speech/rpc-schemas";
import {
  buildGroqModelOptions,
  buildGroqVoiceOptions,
  buildOpenAiModelOptions,
  getSpeechProviders,
  getSpeechSite,
  groqVoiceForModel,
  resolveGroqVoice,
  formatLanguages,
  formatModelSize,
  getLocalModelState,
  summarizeSpeechSite,
} from "./voice-settings";

function model(overrides: Partial<LocalSpeechModel>): LocalSpeechModel {
  return {
    id: "parakeet-tdt-0.6b-v2-int8",
    kind: "stt",
    label: "Parakeet v2",
    description: "Accurate English transcription.",
    languages: ["en"],
    downloadSizeBytes: 482_468_385,
    isDefault: true,
    inUse: true,
    status: "installed",
    ...overrides,
  };
}

const catalog = [
  model({}),
  model({
    id: "parakeet-tdt-110m-en-int8",
    label: "Parakeet Small",
    isDefault: false,
    status: "not_installed",
    inUse: false,
  }),
  model({ id: "kokoro-en-v0_19", kind: "tts", label: "Kokoro", inUse: false }),
];

const noGroq = { groqTextToSpeech: false, groqSpeechToText: false };
const withGroq = { groqTextToSpeech: true, groqSpeechToText: true };

describe("voice settings", () => {
  it("keeps local STT language from the wire when opening a provider sheet", () => {
    const features = {
      dictation: { enabled: true, stt: { provider: "local", language: "fr" } },
      voiceMode: {
        enabled: false,
        stt: { provider: "local", language: "de" },
        tts: { provider: "local" },
      },
    };
    expect(getSpeechSite(features, "dictation.stt", noGroq)).toMatchObject({
      provider: "local",
      language: "fr",
    });
    expect(getSpeechSite(features, "voiceMode.stt", noGroq)).toMatchObject({
      provider: "local",
      language: "de",
    });
  });

  it("summarizes a local site by its model, falling back to the catalog default", () => {
    const summary = (modelId?: string) =>
      summarizeSpeechSite({
        siteId: "dictation.stt",
        site: { provider: "local", model: modelId },
        envOverrides: {},
        localModels: catalog,
      });
    expect(summary()).toEqual({ kind: "local", model: "Parakeet v2" });
    expect(summary("parakeet-tdt-110m-en-int8")).toEqual({
      kind: "local",
      model: "Parakeet Small",
    });
  });

  it("flags an OpenAI site with no saved key and no env key", () => {
    const summary = (envOverrides: Record<string, string>) =>
      summarizeSpeechSite({
        siteId: "voiceMode.tts",
        site: { provider: "openai", hasApiKey: false },
        envOverrides,
        localModels: catalog,
      });
    expect(summary({})).toEqual({ kind: "openai", model: "tts-1", missingKey: true });
    expect(summary({ "features.voiceMode.tts.apiKey": "OPENAI_API_KEY" })).toEqual({
      kind: "openai",
      model: "tts-1",
      missingKey: false,
    });
  });

  it("keeps a custom OpenAI-compatible model id selectable", () => {
    expect(buildOpenAiModelOptions("stt", "my-whisper").at(-1)).toEqual({
      value: "my-whisper",
      label: "my-whisper",
    });
  });

  it("offers Groq on a host that has it", () => {
    expect(getSpeechProviders("voiceMode.tts", withGroq)).toEqual(["local", "openai", "groq"]);
    expect(getSpeechProviders("voiceMode.tts", noGroq)).toEqual(["local", "openai"]);
    expect(getSpeechProviders("voiceMode.stt", withGroq)).toEqual(["local", "openai", "groq"]);
    expect(getSpeechProviders("voiceMode.stt", noGroq)).toEqual(["local", "openai"]);
    expect(
      getSpeechProviders("voiceMode.stt", { groqTextToSpeech: true, groqSpeechToText: false }),
    ).toEqual(["local", "openai"]);
    expect(getSpeechProviders("dictation.stt", withGroq)).toEqual(["local", "openai", "groq"]);
    expect(getSpeechProviders("dictation.stt", noGroq)).toEqual(["local", "openai"]);
  });

  it("reads a Groq site where Groq is offered and leaves it unknown elsewhere", () => {
    const groq = { provider: "groq", hasApiKey: true, model: "canopylabs/orpheus-arabic-saudi" };
    const features = {
      dictation: { enabled: true, stt: groq },
      voiceMode: { enabled: true, stt: groq, tts: { ...groq, voice: "noura" } },
    };
    expect(getSpeechSite(features, "voiceMode.tts", withGroq)).toEqual({
      provider: "groq",
      hasApiKey: true,
      model: "canopylabs/orpheus-arabic-saudi",
      voice: "noura",
    });
    expect(getSpeechSite(features, "voiceMode.tts", noGroq)).toEqual({
      provider: "unknown",
      id: "groq",
    });
    expect(getSpeechSite(features, "voiceMode.stt", withGroq)).toEqual({
      provider: "groq",
      hasApiKey: true,
      model: "canopylabs/orpheus-arabic-saudi",
    });
    expect(getSpeechSite(features, "dictation.stt", withGroq)).toEqual({
      provider: "groq",
      hasApiKey: true,
      model: "canopylabs/orpheus-arabic-saudi",
    });
    expect(getSpeechSite(features, "dictation.stt", noGroq)).toEqual({
      provider: "unknown",
      id: "groq",
    });
  });

  it("summarizes a Groq listening site by its Whisper model", () => {
    expect(
      summarizeSpeechSite({
        siteId: "voiceMode.stt",
        site: { provider: "groq", hasApiKey: true },
        envOverrides: {},
        localModels: catalog,
      }),
    ).toEqual({ kind: "groq", model: "whisper-large-v3-turbo", missingKey: false });
    expect(buildGroqModelOptions("stt", "whisper-large-v3-turbo").map((o) => o.value)).toEqual([
      "whisper-large-v3-turbo",
      "whisper-large-v3",
    ]);
  });

  it("summarizes a Groq site by its model, or the missing host key", () => {
    const summary = (hasApiKey: boolean, modelId?: string) =>
      summarizeSpeechSite({
        siteId: "voiceMode.tts",
        site: { provider: "groq", hasApiKey, model: modelId },
        envOverrides: {},
        localModels: catalog,
      });
    expect(summary(true)).toEqual({
      kind: "groq",
      model: "canopylabs/orpheus-v1-english",
      missingKey: false,
    });
    expect(summary(false, "canopylabs/orpheus-arabic-saudi")).toEqual({
      kind: "groq",
      model: "canopylabs/orpheus-arabic-saudi",
      missingKey: true,
    });
  });

  it("lists the Groq voices of the selected model", () => {
    expect(
      buildGroqModelOptions("tts", "canopylabs/orpheus-v1-english").map((o) => o.value),
    ).toEqual(["canopylabs/orpheus-v1-english", "canopylabs/orpheus-arabic-saudi"]);
    expect(buildGroqModelOptions("tts", "my-model").at(-1)).toEqual({
      value: "my-model",
      label: "my-model",
    });
    expect(
      buildGroqVoiceOptions("canopylabs/orpheus-v1-english", "troy").map((o) => o.value),
    ).toEqual(["autumn", "diana", "hannah", "austin", "daniel", "troy"]);
    expect(
      buildGroqVoiceOptions("canopylabs/orpheus-arabic-saudi", "abdullah").map((o) => o.value),
    ).toEqual(["abdullah", "fahad", "sultan", "lulwa", "noura", "aisha"]);
    expect(buildGroqVoiceOptions("canopylabs/orpheus-v1-english", "zeus").at(-1)).toEqual({
      value: "zeus",
      label: "zeus",
    });
  });

  it("defaults the Groq voice per model and keeps it across a model change when it fits", () => {
    expect(resolveGroqVoice("canopylabs/orpheus-v1-english", undefined)).toBe("troy");
    expect(resolveGroqVoice("canopylabs/orpheus-arabic-saudi", undefined)).toBe("abdullah");
    expect(resolveGroqVoice("my-model", undefined)).toBe("");
    expect(resolveGroqVoice("canopylabs/orpheus-v1-english", "diana")).toBe("diana");
    expect(groqVoiceForModel("canopylabs/orpheus-arabic-saudi", "troy")).toBe("abdullah");
    expect(groqVoiceForModel("canopylabs/orpheus-v1-english", "diana")).toBe("diana");
    expect(groqVoiceForModel("my-model", "troy")).toBe("troy");
  });

  it("reports download progress as a percentage", () => {
    expect(
      getLocalModelState(model({ status: "downloading", receivedBytes: 241, totalBytes: 482 })),
    ).toEqual({ kind: "downloading", percent: 50 });
    expect(getLocalModelState(model({ status: "downloading" }))).toEqual({
      kind: "downloading",
      percent: null,
    });
  });

  it("formats download sizes", () => {
    expect(formatModelSize(482_468_385)).toBe("482 MB");
    expect(formatModelSize(1_250_000_000)).toBe("1.3 GB");
  });

  it("names a short language list and counts the rest of a long one", () => {
    const formatMore = (languages: string, count: number) => `${languages} and ${count} more`;
    expect(formatLanguages({ languages: ["en", "de"], locale: "en", formatMore })).toBe(
      "English, German",
    );
    const whisper = ["en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca"];
    expect(formatLanguages({ languages: whisper, locale: "en", formatMore })).toBe(
      "English, Chinese, German, Spanish, Russian, Korean, French, Japanese, Portuguese, Turkish and 2 more",
    );
  });
});
