declare module "*.css";
declare module "*.woff2" {
  const src: string;
  export default src;
}
// Written from the build environment by build-env.cjs (gitignored). Metro and vitest resolve the
// module id to that file; typecheck needs only this declaration.
declare module "@paseo/build-env" {
  export const buildEnv: { snapshotRevision: string; snapshotStamp: string; iosSlot: string };
}
