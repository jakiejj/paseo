import { afterEach, describe, expect, it } from "vitest";
import { locateQuoteRange, occurrenceOfSelection } from "./reaction-anchor.web";

function mountReply(html: string): HTMLElement {
  const reply = document.createElement("div");
  reply.setAttribute("data-assistant-message-id", "reply-1");
  reply.innerHTML = html;
  document.body.append(reply);
  return reply;
}

function textNode(reply: HTMLElement, text: string): Text {
  const walker = document.createTreeWalker(reply, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (node.textContent === text) return node as Text;
  }
  throw new Error(`no text node ${text}`);
}

afterEach(() => {
  window.getSelection()?.removeAllRanges();
  document.body.replaceChildren();
});

describe("locateQuoteRange", () => {
  const reply = () =>
    mountReply(
      "<p>Use the <strong>cache</strong> here.</p><p>Second paragraph.</p><p>Use the cache again.</p>",
    );

  it("finds the occurrence's text across inline markup, with a rect to anchor a chip to", () => {
    const root = reply();
    const first = locateQuoteRange(root, "Use the cache", 0);
    const second = locateQuoteRange(root, "Use the cache", 1);
    expect(first?.toString()).toBe("Use the cache");
    expect(second?.toString()).toBe("Use the cache");
    expect(second?.getClientRects().length).toBeGreaterThan(0);
    expect(locateQuoteRange(root, "Use the cache", 2)).toBeNull();
  });

  it("matches across paragraphs, where the rendered text has a block boundary", () => {
    const root = reply();
    const range = locateQuoteRange(root, "here. Second paragraph.", 0);
    expect(range?.toString()).toBe("here.Second paragraph.");
  });

  it("finds nothing once the reply text no longer has the quote", () => {
    expect(locateQuoteRange(reply(), "Use the cache anew", 0)).toBeNull();
  });

  it("matches a quote taken from the Markdown source against the rendered bold text", () => {
    const root = mountReply("<p>This is <strong>bold</strong> text.</p>");
    expect(locateQuoteRange(root, "This is **bold** text.", 0)?.toString()).toBe(
      "This is bold text.",
    );
  });
});

describe("occurrenceOfSelection", () => {
  it("counts the selection as the occurrence it starts at, so the chip lands on the quoted one", () => {
    const root = mountReply("<p>Use the cache.</p><p>Use the cache again.</p>");
    const range = document.createRange();
    const target = textNode(root, "Use the cache again.");
    range.setStart(target, 0);
    range.setEnd(target, 13);
    expect(range.toString()).toBe("Use the cache");
    expect(occurrenceOfSelection(range, "Use the cache")).toBe(1);
  });

  it("is undefined outside a reply", () => {
    const outside = document.createElement("p");
    outside.textContent = "Use the cache";
    document.body.append(outside);
    const range = document.createRange();
    range.selectNodeContents(outside);
    expect(occurrenceOfSelection(range, "Use the cache")).toBeUndefined();
  });
});
