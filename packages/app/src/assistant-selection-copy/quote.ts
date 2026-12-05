/** The selection's Markdown as a blockquote: `> ` before every line, `>` alone on a blank one. */
export function formatQuote(markdown: string): string {
  const text = markdown.replace(/\r\n?/g, "\n").trim();
  if (!text) return "";
  return text
    .split("\n")
    .map((line) => (line.trim() ? `> ${line}` : ">"))
    .join("\n");
}

/**
 * The prompt with a quote of `markdown` appended, a blank line after it for the reply. A prompt
 * that already has text keeps it and gets a blank line before the quote, so quotes taken one
 * after another stack in the order they were taken.
 */
export function appendQuote(prompt: string, markdown: string): string {
  const quote = formatQuote(markdown);
  if (!quote) return prompt;
  const head = prompt.replace(/\s+$/, "");
  return `${head ? `${head}\n\n` : ""}${quote}\n\n`;
}

/** The quick replies offered next to Quote when text of an agent's reply is selected. */
export const QUICK_EMOJIS: readonly string[] = ["👍", "👎", "❓", "🤔", "✋"];

/** What a quick reply sends: the quote, then the emoji as the reply body (a quote reply's shape). */
export function formatReactionReply(markdown: string, emoji: string): string {
  const quote = formatQuote(markdown);
  return quote ? `${quote}\n\n${emoji}` : emoji;
}
