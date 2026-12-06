import { expect, test } from "bun:test";
import { findPlainUrlAt, isLinkModifier, openSafeUrl, validateHttpUrl } from "./links";

test("validateHttpUrl allows only http and https URLs", () => {
  expect(validateHttpUrl("https://example.com/path?a=1#frag")).toBe("https://example.com/path?a=1#frag");
  expect(validateHttpUrl("http://localhost:8080/health")).toBe("http://localhost:8080/health");
  expect(validateHttpUrl("  HTTPS://EXAMPLE.COM/A  ")).toBe("https://example.com/A");
});

test("validateHttpUrl rejects dangerous and non-http schemes", () => {
  const blocked = [
    "javascript:alert(1)",
    "JAVASCRIPT:alert(1)",
    "java\nscript:alert(1)",
    "java\tscript:alert(1)",
    "data:text/html,<script>alert(1)</script>",
    "file:///etc/passwd",
    "vbscript:msgbox(1)",
    "mailto:user@example.com",
    "blob:https://example.com/123",
    "about:blank",
    "/relative/path",
    "not a url",
    "",
    "   ",
    "https://example.com/\x00evil",
  ];
  for (const raw of blocked) {
    expect(validateHttpUrl(raw)).toBeNull();
  }
});

test("isLinkModifier checks Cmd on Mac and Ctrl elsewhere without Alt", () => {
  expect(isLinkModifier({ metaKey: true, ctrlKey: false, altKey: false }, true)).toBe(true);
  expect(isLinkModifier({ metaKey: false, ctrlKey: true, altKey: false }, true)).toBe(false);
  expect(isLinkModifier({ metaKey: true, ctrlKey: true, altKey: false }, true)).toBe(false);
  expect(isLinkModifier({ metaKey: true, ctrlKey: false, altKey: true }, true)).toBe(false);

  expect(isLinkModifier({ metaKey: false, ctrlKey: true, altKey: false }, false)).toBe(true);
  expect(isLinkModifier({ metaKey: true, ctrlKey: false, altKey: false }, false)).toBe(false);
  expect(isLinkModifier({ metaKey: false, ctrlKey: true, altKey: true }, false)).toBe(false);
});

test("findPlainUrlAt hit-tests URLs, trims punctuation, and handles balanced parens", () => {
  const line = "visit https://en.wikipedia.org/wiki/Rust_(programming_language). ok";
  const hit = findPlainUrlAt(line, 10);
  expect(hit).toEqual({
    url: "https://en.wikipedia.org/wiki/Rust_(programming_language)",
    startCol: 6,
    endCol: 63,
  });
  expect(findPlainUrlAt(line, 5)).toBeNull();
  expect(findPlainUrlAt(line, 63)).toBeNull();
  expect(findPlainUrlAt("(see http://example.com/a?x=1, next)", 10)).toEqual({
    url: "http://example.com/a?x=1",
    startCol: 5,
    endCol: 29,
  });
});

test("findPlainUrlAt accounts for wide-character column offsets", () => {
  // "中" occupies cols 0..2, space at col 2, URL starts at col 3.
  const text = "中 https://a.b";
  const colOfOffset = [0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];
  const widthOfOffset = [2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
  expect(findPlainUrlAt(text, 2, colOfOffset, widthOfOffset)).toBeNull();
  expect(findPlainUrlAt(text, 3, colOfOffset, widthOfOffset)).toEqual({
    url: "https://a.b/",
    startCol: 3,
    endCol: 14,
  });
});

test("openSafeUrl opens only validated http/https URLs", () => {
  const opened: string[] = [];
  expect(openSafeUrl("javascript:alert(1)", (u) => opened.push(u))).toBe(false);
  expect(openSafeUrl("file:///etc/passwd", (u) => opened.push(u))).toBe(false);
  expect(openSafeUrl("https://thurm.sh/docs", (u) => opened.push(u))).toBe(true);
  expect(opened).toEqual(["https://thurm.sh/docs"]);
});
