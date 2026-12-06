import { describe, expect, it } from "vitest";
import {
  listUnreachedHosts,
  parseNtfyServerDraft,
  parseNtfyTopicDraft,
  resolveNtfySubscribeLink,
} from "./ntfy-model";

const link = {
  url: "https://ntfy.sh/paseo-abc",
  app_url: "ntfy://ntfy.sh/paseo-abc?display=Paseo",
  topic: "paseo-abc",
  server: "https://ntfy.sh",
};

describe("parseNtfyTopicDraft", () => {
  it("accepts ntfy topic names and trims them", () => {
    expect(parseNtfyTopicDraft("  my_topic-1 ")).toBe("my_topic-1");
  });

  it("rejects empty, spaced, slashed and overlong topics", () => {
    expect(parseNtfyTopicDraft("")).toBeNull();
    expect(parseNtfyTopicDraft("two words")).toBeNull();
    expect(parseNtfyTopicDraft("a/b")).toBeNull();
    expect(parseNtfyTopicDraft("x".repeat(65))).toBeNull();
  });
});

describe("resolveNtfySubscribeLink", () => {
  it("opens the ntfy app link on Android", () => {
    expect(resolveNtfySubscribeLink(link, "android")).toBe(link.app_url);
  });

  it("opens the web URL elsewhere", () => {
    expect(resolveNtfySubscribeLink(link, "ios")).toBe(link.url);
    expect(resolveNtfySubscribeLink(link, "web")).toBe(link.url);
  });

  it("falls back to the web URL when there is no app link", () => {
    expect(resolveNtfySubscribeLink({ ...link, app_url: "" }, "android")).toBe(link.url);
  });
});

describe("listUnreachedHosts", () => {
  it("lists each unreached host once", () => {
    expect(listUnreachedHosts(["h2", " h3 ", "h2", ""])).toEqual(["h2", "h3"]);
    expect(listUnreachedHosts(undefined)).toEqual([]);
  });
});

describe("parseNtfyServerDraft", () => {
  it("accepts http and https URLs, trimmed and without a trailing slash", () => {
    expect(parseNtfyServerDraft(" https://ntfy.example.com/ ")).toBe("https://ntfy.example.com");
    expect(parseNtfyServerDraft("http://10.0.0.5:8080/ntfy")).toBe("http://10.0.0.5:8080/ntfy");
  });

  it("treats an empty draft as clearing the override", () => {
    expect(parseNtfyServerDraft("  ")).toBe("");
  });

  it("rejects other schemes, missing hosts, queries, fragments and spaces", () => {
    expect(parseNtfyServerDraft("ntfy.sh")).toBeNull();
    expect(parseNtfyServerDraft("ftp://ntfy.sh")).toBeNull();
    expect(parseNtfyServerDraft("https://")).toBeNull();
    expect(parseNtfyServerDraft("https://ntfy.sh?x=1")).toBeNull();
    expect(parseNtfyServerDraft("https://ntfy.sh#top")).toBeNull();
    expect(parseNtfyServerDraft("https://ntfy .sh")).toBeNull();
  });
});
