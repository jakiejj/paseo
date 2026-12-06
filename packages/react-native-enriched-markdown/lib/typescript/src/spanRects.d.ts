export interface SpanLineRect {
    x: number;
    y: number;
    width: number;
    height: number;
  lineRight?: number;
}
/** Reads the native `lines` payload: a JSON array of [x, y, width, height, lineRight]. Anything else is no rects. */
export declare function parseSpanRects(json: string): SpanLineRect[];
