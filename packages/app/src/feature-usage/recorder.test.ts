import { describe, expect, it, vi, afterEach } from "vitest";
import { FeatureUsageRecorder, type FeatureUsagePayload } from "./recorder";

afterEach(() => {
  vi.useRealTimers();
});

function make(send: (p: FeatureUsagePayload) => Promise<unknown>, extra = {}) {
  return new FeatureUsageRecorder({ send, registry: ["sidebar.foldAll", "pairing.qr"], ...extra });
}

describe("FeatureUsageRecorder", () => {
  it("batches counts per id and sends them after the interval", async () => {
    vi.useFakeTimers();
    const send = vi.fn<(payload: FeatureUsagePayload) => Promise<unknown>>(async () => undefined);
    const r = make(send);
    r.record("sidebar.foldAll");
    r.record("sidebar.foldAll");
    r.record("pairing.qr");
    expect(send).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(30_000);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send.mock.calls[0]![0].counts).toEqual([
      { id: "sidebar.foldAll", n: 2 },
      { id: "pairing.qr", n: 1 },
    ]);
    expect(r.pending()).toEqual({});
  });

  it("sends the registry with the first call of a connection only", async () => {
    const send = vi.fn<(payload: FeatureUsagePayload) => Promise<unknown>>(async () => undefined);
    const r = make(send, { batchSize: 1 });
    r.record("pairing.qr");
    await r.flush();
    r.record("pairing.qr");
    await r.flush();
    expect(send.mock.calls[0]![0].registry).toEqual(["sidebar.foldAll", "pairing.qr"]);
    expect(send.mock.calls[1]![0].registry).toBeUndefined();
    r.resetConnection();
    r.record("pairing.qr");
    await r.flush();
    expect(send.mock.calls[2]![0].registry).toEqual(["sidebar.foldAll", "pairing.qr"]);
  });

  it("keeps counts buffered while the host is unreachable and sends them later", async () => {
    vi.useFakeTimers();
    let online = false;
    const send = vi.fn<(payload: FeatureUsagePayload) => Promise<unknown>>(async () => {
      if (!online) throw new Error("offline");
    });
    const r = make(send);
    r.record("sidebar.foldAll");
    await r.flush();
    expect(r.pending()).toEqual({ "sidebar.foldAll": 1 });
    online = true;
    await r.flush();
    expect(r.pending()).toEqual({});
    expect(send).toHaveBeenCalledTimes(2);
  });

  it("drops new ids past the cap but keeps counting known ids", () => {
    const send = vi.fn<(payload: FeatureUsagePayload) => Promise<unknown>>(async () => undefined);
    const r = make(send, { maxIds: 2, batchSize: 100 });
    r.record("a.one");
    r.record("a.two");
    r.record("a.three");
    r.record("a.one");
    expect(r.pending()).toEqual({ "a.one": 2, "a.two": 1 });
  });

  it("flushes early when the batch size is reached", async () => {
    const send = vi.fn(async () => undefined);
    const r = make(send, { batchSize: 2 });
    r.record("a.one");
    r.record("a.two");
    await vi.waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    expect(send).toHaveBeenCalledTimes(1);
  });

  it("ignores records after dispose", () => {
    const send = vi.fn(async () => undefined);
    const r = make(send);
    r.dispose();
    r.record("pairing.qr");
    expect(r.pending()).toEqual({});
  });
});
