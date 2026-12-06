import { describe, expect, it } from "vitest";
import {
  classifyGroqKeyError,
  describeClusterMembership,
  describeGroqKey,
  parseGroqKeyDraft,
  toDaemonStatusRows,
} from "./daemon-model";

const status = {
  host_id: "h_abc",
  host_name: "workstation",
  version: "0.4.0",
  uptime_secs: 3_900,
  home: "/home/me/.paseo-rs",
  listen: "127.0.0.1:7767",
  log_file: "/home/me/.paseo-rs/daemon.log",
};

describe("describeClusterMembership", () => {
  it("is solo when no other host is listed", () => {
    expect(describeClusterMembership([])).toEqual({ kind: "solo" });
  });

  it("counts the other members and those online, naming each", () => {
    expect(
      describeClusterMembership([
        { serverId: "h2", label: "laptop", status: "online" },
        { serverId: "h3", label: " ", status: "offline" },
      ]),
    ).toEqual({ kind: "member", others: 2, online: 1, names: ["laptop", "h3"] });
  });
});

describe("toDaemonStatusRows", () => {
  it("formats uptime and passes the rest through", () => {
    expect(toDaemonStatusRows(status)).toEqual({
      version: "0.4.0",
      uptime: "1h 5m",
      listen: "127.0.0.1:7767",
      home: "/home/me/.paseo-rs",
      logFile: "/home/me/.paseo-rs/daemon.log",
    });
  });

  it("shows seconds for a host that just started", () => {
    expect(toDaemonStatusRows({ ...status, uptime_secs: 12 }).uptime).toBe("12s");
  });
});

describe("describeGroqKey", () => {
  it("shows a config key read-only", () => {
    expect(describeGroqKey({ set: true, source: "config" })).toEqual({
      display: "config",
      editable: false,
      clearable: false,
    });
  });

  it("lets a stored key be changed and cleared", () => {
    expect(describeGroqKey({ set: true, source: "stored" })).toEqual({
      display: "set",
      editable: true,
      clearable: true,
    });
  });

  it("offers to set a key when there is none", () => {
    expect(describeGroqKey({ set: false, source: "none" })).toEqual({
      display: "notSet",
      editable: true,
      clearable: false,
    });
  });
});

describe("parseGroqKeyDraft", () => {
  it("trims the key", () => {
    expect(parseGroqKeyDraft("  gsk_abc\n")).toBe("gsk_abc");
  });

  it("rejects a blank draft", () => {
    expect(parseGroqKeyDraft("")).toBeNull();
    expect(parseGroqKeyDraft("   ")).toBeNull();
  });
});

describe("classifyGroqKeyError", () => {
  it("recognizes the daemon's conflict code", () => {
    const error = Object.assign(new Error("set in config.toml"), { code: "conflict" });
    expect(classifyGroqKeyError(error)).toBe("conflict");
  });

  it("treats anything else as a failed save", () => {
    const error = Object.assign(new Error("lost"), { code: "DAEMON_CONNECTION_LOST" });
    expect(classifyGroqKeyError(error)).toBe("failed");
    expect(classifyGroqKeyError("conflict")).toBe("failed");
  });
});
