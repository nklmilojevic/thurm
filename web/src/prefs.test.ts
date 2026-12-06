import { expect, test } from "bun:test";
import {
  DEFAULT_FONT_FAMILY,
  DEFAULT_FONT_SIZE,
  MAX_FONT_SIZE,
  MIN_FONT_SIZE,
  clampFontSize,
  loadFontPrefs,
  resetFontPrefs,
  sanitizeFontFamily,
  saveFontPrefs,
} from "./prefs";

function memStorage(initial: Record<string, string> = {}) {
  const map = new Map<string, string>(Object.entries(initial));
  return {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => {
      map.set(k, v);
    },
    removeItem: (k: string) => {
      map.delete(k);
    },
    map,
  };
}

test("clampFontSize bounds sizes between 9 and 32", () => {
  expect(clampFontSize(null)).toBe(DEFAULT_FONT_SIZE);
  expect(clampFontSize("bad")).toBe(DEFAULT_FONT_SIZE);
  expect(clampFontSize(0)).toBe(DEFAULT_FONT_SIZE);
  expect(clampFontSize(-5)).toBe(DEFAULT_FONT_SIZE);
  expect(clampFontSize(4)).toBe(MIN_FONT_SIZE);
  expect(clampFontSize(9.4)).toBe(9);
  expect(clampFontSize(18.6)).toBe(19);
  expect(clampFontSize(999)).toBe(MAX_FONT_SIZE);
});

test("sanitizeFontFamily strips unsafe CSS characters and falls back when empty", () => {
  expect(sanitizeFontFamily("")).toBe(DEFAULT_FONT_FAMILY);
  expect(sanitizeFontFamily("   ")).toBe(DEFAULT_FONT_FAMILY);
  expect(sanitizeFontFamily('Menlo; background: red; {}\n"Mono"')).toBe('Menlo background: red "Mono"');
});

test("load, save, and reset font preferences round-trip through storage", () => {
  const store = memStorage();
  expect(loadFontPrefs(store)).toEqual({ family: DEFAULT_FONT_FAMILY, size: DEFAULT_FONT_SIZE });

  const saved = saveFontPrefs({ family: "Fira Code, monospace", size: 48 }, store);
  expect(saved).toEqual({ family: "Fira Code, monospace", size: MAX_FONT_SIZE });
  expect(loadFontPrefs(store)).toEqual(saved);

  const reset = resetFontPrefs(store);
  expect(reset).toEqual({ family: DEFAULT_FONT_FAMILY, size: DEFAULT_FONT_SIZE });
  expect(store.map.size).toBe(0);
});
