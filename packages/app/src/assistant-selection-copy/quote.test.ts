import { describe, expect, it } from "vitest";
import { appendQuote, formatQuote } from "./quote";

describe("formatQuote", () => {
  it("prefixes every line and keeps blank lines inside the quote", () => {
    expect(formatQuote("First line\n\n- item\r\nlast\n")).toBe("> First line\n>\n> - item\n> last");
  });

  it("is empty for whitespace", () => {
    expect(formatQuote(" \n ")).toBe("");
  });
});

describe("appendQuote", () => {
  it("starts an empty prompt with the quote and a blank line for the reply", () => {
    expect(appendQuote("", "Hello")).toBe("> Hello\n\n");
  });

  it("stacks a second quote after the first", () => {
    const once = appendQuote("", "one");
    expect(appendQuote(once, "two")).toBe("> one\n\n> two\n\n");
  });

  it("keeps typed text and separates it from the quote", () => {
    expect(appendQuote("Why is this?\n", "because")).toBe("Why is this?\n\n> because\n\n");
  });

  it("leaves the prompt alone for an empty selection", () => {
    expect(appendQuote("draft", "  ")).toBe("draft");
  });
});
