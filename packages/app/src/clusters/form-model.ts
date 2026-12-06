import { isEtAddress } from "@/rust-host/et/et-address";
import {
  type Cluster,
  type EntryAddress,
  formatEntryAddress,
  parseEntryAddressLines,
} from "./model";

export type ClusterFormMode = { kind: "create" } | { kind: "edit"; cluster: Cluster };

export interface ClusterFormSubmission {
  name: string;
  addresses: EntryAddress[];
  /** Null in edit mode when the token field was left empty: keep the stored token. */
  token: string | null;
}

export type ClusterFormFieldError =
  | { field: "name"; code: "required" }
  | { field: "addresses"; code: "required" }
  | { field: "addresses"; code: "invalid"; invalid: string[] }
  | { field: "token"; code: "required" };

export type ClusterFormSubmitState =
  | { status: "idle" }
  | { status: "pending" }
  | { status: "failed"; reason: "unreachable" | "save"; detail: string };

export interface ClusterFormState {
  mode: ClusterFormMode;
  name: string;
  addressesText: string;
  token: string;
  errors: ClusterFormFieldError[];
  submit: ClusterFormSubmitState;
}

export type ClusterFormSaveResult =
  | { status: "saved" }
  | { status: "failed"; reason: "unreachable" | "save"; detail: string };

export interface ClusterFormModel {
  getState(): ClusterFormState;
  subscribe(listener: () => void): () => void;
  setName(value: string): void;
  setAddressesText(value: string): void;
  setToken(value: string): void;
  /** Validates, then hands the values to `save`. Resolves true when the form can close. */
  submit(
    save: (submission: ClusterFormSubmission) => Promise<ClusterFormSaveResult>,
  ): Promise<boolean>;
  close(): void;
}

function initialState(mode: ClusterFormMode): ClusterFormState {
  const cluster = mode.kind === "edit" ? mode.cluster : null;
  return {
    mode,
    name: cluster?.name ?? "",
    addressesText: cluster ? cluster.addresses.map(formatEntryAddress).join("\n") : "",
    token: "",
    errors: [],
    submit: { status: "idle" },
  };
}

function validate(
  state: ClusterFormState,
):
  | { ok: true; submission: ClusterFormSubmission }
  | { ok: false; errors: ClusterFormFieldError[] } {
  const errors: ClusterFormFieldError[] = [];
  const name = state.name.trim();
  if (!name) errors.push({ field: "name", code: "required" });
  const parsed = parseEntryAddressLines(state.addressesText);
  if (!parsed.ok) errors.push({ field: "addresses", code: "invalid", invalid: parsed.invalid });
  else if (parsed.addresses.length === 0) errors.push({ field: "addresses", code: "required" });
  const token = state.token.trim();
  const keepsToken = state.mode.kind === "edit" && token === "";
  if (!token && !keepsToken) errors.push({ field: "token", code: "required" });
  if (errors.length > 0 || !parsed.ok) return { ok: false, errors };
  return {
    ok: true,
    submission: { name, addresses: parsed.addresses, token: keepsToken ? null : token },
  };
}

export interface ClusterFormOptions {
  /**
   * A new cluster given an et:// address is joined over the ET tunnel, which Add host sets up
   * (key pair, verified host key): the form hands the address over instead of rejecting it.
   */
  openEt?: (address: string) => void;
}

function etLine(text: string): string | null {
  for (const line of text.split("\n")) {
    if (isEtAddress(line)) return line.trim();
  }
  return null;
}

export function openClusterForm(
  mode: ClusterFormMode,
  options: ClusterFormOptions = {},
): ClusterFormModel {
  let state = initialState(mode);
  let closed = false;
  const listeners = new Set<() => void>();

  function publish(patch: Partial<ClusterFormState>): void {
    if (closed) return;
    state = { ...state, ...patch };
    for (const listener of listeners) listener();
  }

  function clearFieldError(field: ClusterFormFieldError["field"]): Partial<ClusterFormState> {
    return { errors: state.errors.filter((error) => error.field !== field) };
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    setName(value) {
      publish({ name: value, ...clearFieldError("name") });
    },
    setAddressesText(value) {
      publish({ addressesText: value, ...clearFieldError("addresses") });
    },
    setToken(value) {
      publish({ token: value, ...clearFieldError("token") });
    },
    async submit(save) {
      if (state.submit.status === "pending") return false;
      const et = mode.kind === "create" && options.openEt ? etLine(state.addressesText) : null;
      if (et && options.openEt) {
        options.openEt(et);
        return true;
      }
      const result = validate(state);
      if (!result.ok) {
        publish({ errors: result.errors, submit: { status: "idle" } });
        return false;
      }
      publish({ errors: [], submit: { status: "pending" } });
      const saved = await save(result.submission);
      if (saved.status === "saved") return true;
      publish({ submit: { status: "failed", reason: saved.reason, detail: saved.detail } });
      return false;
    },
    close() {
      closed = true;
      listeners.clear();
    },
  };
}
