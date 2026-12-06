// The one place a host's version is joined with its build revision. It mirrors
// `paseo_protocol::version_label` in rust/crates/protocol/src/lib.rs: `<version>-<revision>`, or the
// plain version when the build has no revision. Versions are never compared through this string:
// compare the plain version.
export function buildVersionLabel(version: string, revision?: string | null): string {
  const rev = revision?.trim();
  return rev ? `${version}-${rev}` : version;
}
