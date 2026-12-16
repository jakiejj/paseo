export const service = /^[a-z0-9]{1,24}-[0-9a-f]{32}$/;
// Persist a stable, non-routable identifier in the existing direct profile.
// Only the pinned native transport resolves it, via Bonjour on every dial.
export const suffix = ".paseo.invalid:443";
export function lanService(endpoint: string) {
  const name = endpoint.endsWith(suffix) ? endpoint.slice(0, -suffix.length) : "";
  return service.test(name) ? name : null;
}
