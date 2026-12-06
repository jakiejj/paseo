// Sends a file to a host for an agent or terminal to read; the host answers with the path it
// stored it at. This file serves the TypeScript daemon through its client; `upload.rust.ts` serves
// the Rust daemon.

export interface HostFileUpload {
  fileName: string;
  mimeType: string;
  bytes: Uint8Array;
}

export interface HostUploadedFile {
  type: "uploaded_file";
  id: string;
  fileName: string;
  mimeType: string;
  size: number;
  /** Absolute on the host. */
  path: string;
}

export interface HostFileUploadResult {
  requestId: string;
  file: HostUploadedFile | null;
  error: string | null;
}

export interface HostFileUploadClient {
  uploadFile(input: HostFileUpload): Promise<HostFileUploadResult>;
}

/** A failed upload comes back as `error` with a null `file`. */
export function uploadHostFile(
  client: HostFileUploadClient,
  input: HostFileUpload,
): Promise<HostFileUploadResult> {
  return client.uploadFile(input);
}
