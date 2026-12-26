import { describe, expect, it, vi } from "vitest";
import type { UserMessageItem } from "@/types/stream";
import { createUnloadedPromptLookup } from "./unloaded-prompt";

const prompt = (seq: number): UserMessageItem => ({
  kind: "user_message",
  id: `p${seq}`,
  text: `prompt ${seq}`,
  timestamp: new Date(0),
  timelineCursor: { epoch: "rs", seq, anchorSeq: seq },
});

function mount(find: (seq: number) => Promise<UserMessageItem | null>) {
  const onSettled = vi.fn();
  const spy = vi.fn(find);
  return { lookup: createUnloadedPromptLookup({ find: spy, onSettled }), find: spy, onSettled };
}

describe("unloaded prompt lookup", () => {
  it("reads the prompt once and keeps it until the loaded rows reach it", async () => {
    const { lookup, find, onSettled } = mount(async (seq) => prompt(seq > 50 ? 50 : 10));
    expect(lookup.get(400)).toBeUndefined();
    expect(lookup.get(400)).toBeUndefined();
    await vi.waitFor(() => expect(onSettled).toHaveBeenCalledTimes(1));
    expect(lookup.get(400)?.id).toBe("p50");
    // An older page that still starts inside the turn.
    expect(lookup.get(200)?.id).toBe("p50");
    expect(find).toHaveBeenCalledTimes(1);

    expect(lookup.get(50)).toBeUndefined();
    await vi.waitFor(() => expect(lookup.get(50)?.id).toBe("p10"));
    expect(find).toHaveBeenCalledTimes(2);
  });

  it("answers none when the read fails", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { lookup, find } = mount(async () => Promise.reject(new Error("offline")));
    lookup.get(400);
    await vi.waitFor(() => expect(lookup.get(400)).toBeNull());
    expect(find).toHaveBeenCalledTimes(1);
    warn.mockRestore();
  });
});
