export { default as EnrichedMarkdownText } from './native/EnrichedMarkdownText';
export function isMarkdownParserReady() {
  return true;
}
export function preloadMarkdownParser() {
  return Promise.resolve();
}
export function getLoadedKaTeX() {
  return null;
}
export function registerKaTeXStyleLoader(_loader) {}
export { DEFAULT_ACCESSIBILITY_LABELS, resolveAccessibilityLabels } from './accessibilityLabelDefaults';
export { EnrichedMarkdownTextInput } from './EnrichedMarkdownTextInput';
