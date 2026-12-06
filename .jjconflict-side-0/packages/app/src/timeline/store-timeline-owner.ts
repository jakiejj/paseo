// The TypeScript daemon's builds sync viewed timelines over `observeTimeline` and
// `fetch_agent_timeline` (viewed-timeline-sync.ts). Rust builds resolve
// store-timeline-owner.rust.ts instead.

import type { CreateStoreTimelineOwner } from "./store-timeline-owner-contract";

export const createStoreTimelineOwner: CreateStoreTimelineOwner = () => null;
