import type { ComponentType } from "react";

/**
 * The component that replaces the changes tree panel, or null to keep the shared git one. Rust
 * builds resolve diff-panel-tree.rust.tsx, which supplies the jj changes panel.
 */
export const changesTreePanelOverride: ComponentType | null = null;
