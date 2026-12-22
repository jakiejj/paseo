import { describe, expect, it } from "vitest";
import { createFileMethods, type FileSource } from "../src/files";
import {
  createHostFileEntry,
  deleteHostFileEntry,
  duplicateHostFileEntry,
  listHostDirectory,
  readHostFile,
  renameHostFileEntry,
  requestHostDownloadToken,
  writeHostFile,
} from "../../../packages/app/src/host-files/operations";

class RpcError extends Error {
  constructor(
    readonly code: string,
    message: string,
    readonly data?: unknown,
  ) {
    super(message);
  }
}

type Params = Record<string, unknown>;
type Handler = (params: Params) => unknown;

function createHost(methods: Record<string, Handler> = {}, supported = true) {
  const calls: Array<{ method: string; params: Params }> = [];
  const uploads: Array<{ params: Params; bytes: Uint8Array }> = [];
  const handlers: Record<string, Handler> = {
    ...methods,
  };
  const source: FileSource = {
    async call(method, params) {
      const record: Params = typeof params === "object" && params !== null ? { ...params } : {};
      calls.push({ method, params: record });
      const handler = handlers[method];
      if (!handler) throw new RpcError("not_found", `no method ${method}`);
      return handler(record);
    },
  };
  const client = createFileMethods(
    {
      rustTopicSource: () => source,
      rustFileUpload: async (params: Record<string, unknown>, bytes: Uint8Array) => {
        uploads.push({ params, bytes });
        return { upload: "u1", path: "big.txt", size: bytes.length, mtime: 42 };
      },
    },
    () => supported,
  );
  const callsTo = (method: string) =>
    calls.filter((call) => call.method === method).map((call) => call.params);
  return { client, handlers, callsTo, uploads };
}

describe("paths", () => {
  it.each([
    ["/repo", "/repo/src/a.ts"],
    ["/", "/repo/.paseo/worktrees/feat/x.ts"],
    ["/repo", "./src/../.gitignore"],
    ["/repo/", "src/a.ts"],
    ["~", "~/notes/todo.md"],
  ])("leaves resolution of %s and %s to the host", async (cwd, path) => {
    const host = createHost({
      "file.read": () => ({ text: "x", size: 1, binary: false, mtime: 5 }),
    });
    await readHostFile(host.client, { cwd, path });
    expect(host.callsTo("file.read")).toEqual([{ cwd, path }]);
    expect(host.callsTo("workspace.list")).toEqual([]);
    expect(host.callsTo("fs.suggest")).toEqual([]);
  });

  it("reports host refusals without retrying with other methods", async () => {
    const denied = () => {
      throw new RpcError("forbidden", "outside every workspace");
    };
    const host = createHost({ "file.read": denied, "fs.entry.delete": denied });
    await expect(
      readHostFile(host.client, { cwd: "/", path: "/etc/passwd" }),
    ).rejects.toMatchObject({ code: "forbidden" });
    expect(await deleteHostFileEntry(host.client, { cwd: "/", path: "/tmp/x" })).toMatchObject({
      success: false,
      error: "outside every workspace",
    });
    expect(host.callsTo("file.download")).toEqual([]);
  });

  it("requires a host update before any cwd call or attachment-like upload", async () => {
    const host = createHost({}, false);
    const target = { cwd: "/repo", path: "big.txt" };
    await expect(readHostFile(host.client, target)).rejects.toThrow(/Update the host/);
    const result = await writeHostFile(host.client, {
      ...target,
      content: "x".repeat(5 * 1024 * 1024 + 1),
      expectedModifiedAt: new Date(0).toISOString(),
    });
    expect(result).toMatchObject({
      status: "error",
      error: expect.stringMatching(/Update the host/),
    });
    expect(host.uploads).toEqual([]);
    expect(host.callsTo("file.read")).toEqual([]);
  });
});

describe("reading", () => {
  it("revalidates an image without receiving bytes", async () => {
    const metadata = { size: 3, mtime: 1000, binary: true, revision: "current" };
    const host = createHost({
      "file.read": (params) =>
        params.if_revision === "current"
          ? { ...metadata, not_modified: true }
          : { ...metadata, base64: "AQID" },
    });
    const first = await host.client.readFile("/repo", "shot.png");
    expect(first.revision).toBe("current");
    const result = await host.client.readFileConditional("/repo", "shot.png", {
      ifRevision: first.revision,
    });
    expect(result).toEqual({
      status: "not_modified",
      path: "shot.png",
      revision: "current",
      modifiedAt: new Date(1000).toISOString(),
      size: 3,
      mime: "image/png",
      kind: "image",
    });
  });

  it("returns fresh content and a new revision on a miss", async () => {
    const host = createHost({
      "file.read": () => ({ text: "fresh", revision: "new", size: 5, binary: false, mtime: 1 }),
    });
    const result = await host.client.readFileConditional("/repo", "notes", { ifRevision: "old" });
    expect(result).toMatchObject({
      status: "modified",
      revision: "new",
      bytes: new TextEncoder().encode("fresh"),
    });
  });
  it("keeps text metadata on a hit and respects maxBytes", async () => {
    const host = createHost({
      "file.read": () => ({ not_modified: true, revision: "r", size: 7, binary: false, mtime: 0 }),
    });
    const result = await host.client.readFileConditional("/repo", "notes", { ifRevision: "r" });
    expect(result).toMatchObject({ status: "not_modified", kind: "text", mime: "text/plain" });
    await expect(
      host.client.readFileConditional("/repo", "notes", { ifRevision: "r", maxBytes: 6 }),
    ).rejects.toThrow("File is too large to display");
  });

  it("lists a directory and throws when it cannot", async () => {
    const host = createHost({
      "file.list": (params) => {
        if (params.path === "gone") throw new RpcError("not_found", "no such directory");
        return [
          { name: "src", path: "src", kind: "dir", size: 0, mtime: 0 },
          { name: "a.ts", path: "a.ts", kind: "file", size: 1, mtime: 86_400_000 },
        ];
      },
    });
    const listing = await listHostDirectory(host.client, { cwd: "/repo", path: "." });
    expect(host.callsTo("file.list")[0]).toEqual({ cwd: "/repo", path: "." });
    expect(listing).toEqual({
      path: ".",
      entries: [
        {
          name: "src",
          path: "src",
          kind: "directory",
          size: 0,
          modifiedAt: new Date(0).toISOString(),
        },
        {
          name: "a.ts",
          path: "a.ts",
          kind: "file",
          size: 1,
          modifiedAt: "1970-01-02T00:00:00.000Z",
        },
      ],
    });
    await listHostDirectory(host.client, { cwd: "/repo", path: "/repo/src" });
    expect(host.callsTo("file.list")[1]).toEqual({ cwd: "/repo", path: "/repo/src" });
    await expect(listHostDirectory(host.client, { cwd: "/repo", path: "gone" })).rejects.toThrow(
      "no such directory",
    );
  });

  it("reads text and images, truncated to maxBytes", async () => {
    const host = createHost({
      "file.read": (params) =>
        params.path === "a.png"
          ? { base64: "AAEC", size: 3, binary: true, mtime: 0 }
          : { text: "hello", size: 5, binary: false, mtime: 0 },
    });
    const text = await readHostFile(host.client, { cwd: "/repo", path: "README.md", maxBytes: 4 });
    expect([text.kind, text.mime, new TextDecoder().decode(text.bytes), text.size]).toEqual([
      "text",
      "text/plain",
      "hell",
      5,
    ]);
    const image = await readHostFile(host.client, { cwd: "/repo", path: "a.png" });
    expect([image.kind, image.mime, [...image.bytes]]).toEqual(["image", "image/png", [0, 1, 2]]);
  });

  it("does not treat invalid file paths as oversized files", async () => {
    const host = createHost({
      "file.read": () => {
        throw new RpcError("bad_request", "invalid path");
      },
    });
    await expect(readHostFile(host.client, { cwd: "/repo", path: "bad" })).rejects.toThrow(
      "invalid path",
    );
    expect(host.callsTo("file.download")).toEqual([]);
  });

  it("reads past 5 MiB with file.download", async () => {
    const parts = ["AAEC", "AwQ="];
    const host = createHost({
      "file.read": () => {
        throw new RpcError("bad_request", "file is larger than 5 MiB", { download: true });
      },
      "file.download": (params) => {
        const index = params.offset === 0 ? 0 : 1;
        return {
          base64: parts[index],
          offset: params.offset,
          size: 5,
          revision: "large",
          mtime: 9,
          eof: index === 1,
        };
      },
    });
    const read = await readHostFile(host.client, { cwd: "/repo", path: "big.bin" });
    expect([...read.bytes]).toEqual([0, 1, 2, 3, 4]);
    expect(read).toMatchObject({
      size: 5,
      revision: "large",
      kind: "binary",
      mime: "application/octet-stream",
      modifiedAt: new Date(9).toISOString(),
    });
    expect(host.callsTo("file.download")).toEqual([
      { cwd: "/repo", path: "big.bin", offset: 0 },
      { cwd: "/repo", path: "big.bin", offset: 3 },
    ]);
  });

  it("hands out a download token, or the error in the payload", async () => {
    const host = createHost({
      "file.download_token": (params) => {
        if (params.path !== "big.bin") throw new RpcError("not_found", "no such file");
        return { token: "tok1", file_name: "big.bin", mime_type: "application/zip", size: 5 };
      },
    });
    const token = await requestHostDownloadToken(host.client, { cwd: "/repo", path: "big.bin" });
    expect(token).toMatchObject({ token: "tok1", fileName: "big.bin", size: 5, error: null });
    expect(host.callsTo("file.download_token")[0]).toEqual({ cwd: "/repo", path: "big.bin" });
    const missing = await requestHostDownloadToken(host.client, { cwd: "/repo", path: "gone" });
    expect(missing).toMatchObject({ token: null, error: "no such file" });
  });
});

describe("writing", () => {
  it("writes over the expected mtime and reports conflicts and errors", async () => {
    let mtime = 86_400_000;
    let exists = true;
    const host = createHost({
      "file.write": (params) => {
        if (!exists) throw new RpcError("conflict", "file changed", { missing: true });
        if (params.if_mtime !== mtime) {
          throw new RpcError("conflict", "file changed", { mtime, size: 3 });
        }
        mtime += 1000;
        return { path: "src/a.ts", size: 5, mtime };
      },
    });
    const target = { cwd: "/repo", path: "src/a.ts" };
    const written = await writeHostFile(host.client, {
      ...target,
      content: "hello",
      expectedModifiedAt: "1970-01-02T00:00:00.000Z",
    });
    expect(written).toEqual({ status: "written", modifiedAt: "1970-01-02T00:00:01.000Z", size: 5 });
    expect(host.callsTo("file.write")[0]).toEqual({
      cwd: "/repo",
      path: "src/a.ts",
      if_mtime: 86_400_000,
      text: "hello",
    });

    await writeHostFile(host.client, {
      ...target,
      content: "AAEC",
      contentEncoding: "base64",
      expectedModifiedAt: "1970-01-02T00:00:01.000Z",
    });
    expect(host.callsTo("file.write")[1]).toMatchObject({ base64: "AAEC" });

    const stale = await writeHostFile(host.client, {
      ...target,
      content: "x",
      expectedModifiedAt: "1970-01-02T00:00:00.000Z",
    });
    expect(stale).toMatchObject({
      status: "conflict",
      version: { status: "ready", size: 3, modifiedAt: "1970-01-02T00:00:02.000Z" },
    });

    exists = false;
    const gone = await writeHostFile(host.client, {
      ...target,
      content: "x",
      expectedModifiedAt: "1970-01-02T00:00:02.000Z",
    });
    expect(gone).toEqual({ status: "conflict", version: { status: "missing", ...target } });

    host.handlers["file.write"] = () => {
      throw new RpcError("forbidden", "read-only");
    };
    const denied = await writeHostFile(host.client, {
      ...target,
      content: "x",
      expectedModifiedAt: "1970-01-02T00:00:02.000Z",
    });
    expect(denied).toEqual({ status: "error", error: "read-only" });
  });

  it("writes over 5 MiB through the connection's upload channel", async () => {
    const host = createHost();
    const content = "x".repeat(5 * 1024 * 1024 + 1);
    const written = await writeHostFile(host.client, {
      cwd: "/repo",
      path: "big.txt",
      content,
      expectedModifiedAt: new Date(0).toISOString(),
    });
    expect(written).toEqual({
      status: "written",
      size: content.length,
      modifiedAt: new Date(42).toISOString(),
    });
    expect(host.callsTo("file.list")).toEqual([]);
    expect(host.uploads).toHaveLength(1);
    expect(host.uploads[0].params).toEqual({
      cwd: "/repo",
      path: "big.txt",
      overwrite: true,
      if_mtime: 0,
    });
    expect(host.uploads[0].bytes.length).toBe(content.length);
    expect(host.callsTo("file.write")).toHaveLength(0);
  });

  it("maps explorer create, rename, duplicate and delete onto fs.entry.*", async () => {
    const entry = (path: unknown) => ({ name: "n", path, kind: "file", size: 0, mtime: 0 });
    const host = createHost({
      "fs.entry.create": (params) => entry(params.path === "." ? "n" : "src/lib"),
      "fs.entry.rename": () => entry("src/b.ts"),
      "fs.entry.duplicate": () => entry("src/a copy.ts"),
      "fs.entry.delete": (params) => {
        if (params.path === "nope") throw new RpcError("not_found", "no such file");
        return { ok: true };
      },
    });
    const created = await createHostFileEntry(host.client, {
      cwd: "/repo",
      parentPath: "/repo/src/",
      name: "lib",
      kind: "directory",
    });
    expect(created).toMatchObject({ parentPath: "/repo/src/", path: "src/lib", success: true });
    expect(host.callsTo("fs.entry.create")[0]).toEqual({
      cwd: "/repo",
      path: "/repo/src/",
      name: "lib",
      kind: "dir",
    });
    const atRoot = await createHostFileEntry(host.client, {
      cwd: "/repo",
      parentPath: ".",
      name: "n",
      kind: "file",
    });
    expect(atRoot.path).toBe("n");

    const renamed = await renameHostFileEntry(host.client, {
      cwd: "/repo",
      path: "src/a.ts",
      name: "b.ts",
    });
    expect(renamed).toMatchObject({ renamedPath: "src/b.ts", success: true });
    expect(host.callsTo("fs.entry.rename")[0]).toEqual({
      cwd: "/repo",
      path: "src/a.ts",
      name: "b.ts",
    });

    const duplicated = await duplicateHostFileEntry(host.client, {
      cwd: "/repo",
      path: "src/a.ts",
    });
    expect(duplicated).toMatchObject({ duplicatedPath: "src/a copy.ts", success: true });

    expect(
      await deleteHostFileEntry(host.client, { cwd: "/repo", path: "src/a.ts" }),
    ).toMatchObject({ success: true, error: null });
    expect(await deleteHostFileEntry(host.client, { cwd: "/repo", path: "nope" })).toMatchObject({
      success: false,
      error: "no such file",
    });
  });
});
