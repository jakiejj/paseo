// The one place a host's version is joined with its build revision. It mirrors
// `paseo_protocol::version_label` in rust/crates/protocol/src/lib.rs: `<stamp>-<first 8 of revision>`
// (the revision's Pacific commit time `YYMMDDHHMM`, e.g. `2612140748-c8c76e54`), `<version>-<revision>` when
// the stamp is unknown, or the plain version when the build has no revision (a release). Never
// compare or key on this string: compare the plain version, key on the full revision. To split
// it, the first 10 characters are the stamp.
export function buildVersionLabel(
  version: string,
  revision?: string | null,
  stamp?: string | null,
): string {
  const rev = revision?.trim();
  if (!rev) return version;
  const when = stamp?.trim();
  return when ? `${when}-${rev.slice(0, 8)}` : `${version}-${rev}`;
}
