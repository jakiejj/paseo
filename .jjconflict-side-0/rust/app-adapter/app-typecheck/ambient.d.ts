// Modules not installed in this checkout type as `any`.
declare module "*";
declare namespace JSX {
  interface IntrinsicElements {
    [name: string]: Record<string, unknown>;
  }
  interface Element {}
  interface ElementChildrenAttribute {
    children: {};
  }
}
