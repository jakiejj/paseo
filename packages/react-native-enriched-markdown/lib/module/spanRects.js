/** Reads the native `lines` payload: a JSON array of [x, y, width, height, lineRight]. Anything else is no rects. */
export function parseSpanRects(json) {
  let parsed;
  try {
    parsed = JSON.parse(json);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  const rects = [];
  for (const line of parsed) {
    if (Array.isArray(line) && (line.length === 4 || line.length === 5) && line.every(value => typeof value === 'number' && Number.isFinite(value))) {
      const [x, y, width, height, lineRight] = line;
      rects.push({
        x,
        y,
        width,
        height,
        ...(lineRight === undefined ? {} : { lineRight })
      });
    }
  }
  return rects;
}
