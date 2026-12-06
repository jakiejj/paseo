import { describe, expect, it } from "vitest";
import { uploadHostFile } from "./upload.rust";

function adapterOnly(): Promise<never> {
  return Promise.reject(new Error("the adapter no longer uploads"));
}

describe("uploadHostFile", () => {
  it("stages the bytes on the upload channel and returns the host path", async () => {
    const uploads: Array<{ params: Record<string, unknown>; bytes: Uint8Array }> = [];
    const client = {
      uploadFile: adapterOnly,
      rustFileUpload: async (params: Record<string, unknown>, bytes: Uint8Array) => {
        uploads.push({ params, bytes });
        return { upload: "u1", path: "/home/me/.paseo/uploads/u1/shot.png", size: bytes.length };
      },
    };
    const result = await uploadHostFile(client, {
      fileName: "shot.png",
      mimeType: "image/png",
      bytes: new Uint8Array([1, 2, 3]),
    });
    expect(uploads).toEqual([{ params: { path: "shot.png" }, bytes: new Uint8Array([1, 2, 3]) }]);
    expect(result).toMatchObject({
      error: null,
      file: {
        type: "uploaded_file",
        id: "u1",
        fileName: "shot.png",
        mimeType: "image/png",
        size: 3,
        path: "/home/me/.paseo/uploads/u1/shot.png",
      },
    });
  });

  it("reports a client without an upload channel as an error", async () => {
    const result = await uploadHostFile(
      { uploadFile: adapterOnly },
      { fileName: "a.txt", mimeType: "text/plain", bytes: new Uint8Array() },
    );
    expect(result).toMatchObject({ file: null, error: expect.any(String) });
  });
});
