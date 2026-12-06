export interface SpanLineRect {
  x: number;
  y: number;
  width: number;
  height: number;
  lineRight?: number;
}

/** Reads the native `lines` payload: a JSON array of [x, y, width, height, lineRight]. Anything else is no rects. */
export function parseSpanRects(json: string): SpanLineRect[] {
  let parsed: unknown;
  try {
    parsed = JSON.parse(json);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  const rects: SpanLineRect[] = [];
  for (const line of parsed) {
    if (
      Array.isArray(line) &&
      (line.length === 4 || line.length === 5) &&
      line.every((value) => typeof value === 'number' && Number.isFinite(value))
    ) {
      const [x, y, width, height, lineRight] = line as [number, number, number, number, number?];
      rects.push({ x, y, width, height, ...(lineRight === undefined ? {} : { lineRight }) });
    }
  }
  return rects;
}
