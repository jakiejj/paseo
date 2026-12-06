import { describe, expect, it, vi } from "vitest";
import { openClusterForm } from "./form-model";

describe("cluster form", () => {
  it("hands an et:// address to the ET flow instead of rejecting it", async () => {
    const openEt = vi.fn();
    const save = vi.fn();
    const form = openClusterForm({ kind: "create" }, { openEt });
    form.setAddressesText("  et://jakie@bakery.entercontinuum.ai  ");
    expect(await form.submit(save)).toBe(true);
    expect(openEt).toHaveBeenCalledWith("et://jakie@bakery.entercontinuum.ai");
    expect(save).not.toHaveBeenCalled();
    expect(form.getState().errors).toEqual([]);
  });

  it("still validates ws:// and host:port addresses", async () => {
    const openEt = vi.fn();
    const form = openClusterForm({ kind: "create" }, { openEt });
    form.setAddressesText("not an address!");
    expect(await form.submit(vi.fn())).toBe(false);
    expect(openEt).not.toHaveBeenCalled();
    expect(form.getState().errors).toContainEqual({
      field: "addresses",
      code: "invalid",
      invalid: ["not an address!"],
    });
  });
});
