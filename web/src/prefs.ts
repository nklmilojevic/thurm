// Font family and size preferences backed by localStorage.

export const DEFAULT_FONT_FAMILY = '"JetBrains Mono", ui-monospace, monospace';
export const DEFAULT_FONT_SIZE = 13;
export const MIN_FONT_SIZE = 9;
export const MAX_FONT_SIZE = 32;

export const FONT_FAMILY_KEY = "thurm.font.family";
export const FONT_SIZE_KEY = "thurm.font.size";

export const FONT_PRESETS: readonly string[] = [
  DEFAULT_FONT_FAMILY,
  "ui-monospace, monospace",
  '"SF Mono", Menlo, monospace',
  '"Cascadia Code", ui-monospace, monospace',
  '"Fira Code", ui-monospace, monospace',
  "Menlo, Monaco, monospace",
];

export type FontPrefs = {
  family: string;
  size: number;
};

export function clampFontSize(raw: number | string | null | undefined): number {
  const num = typeof raw === "number" ? raw : Number(raw);
  if (!Number.isFinite(num) || num <= 0) return DEFAULT_FONT_SIZE;
  return Math.min(MAX_FONT_SIZE, Math.max(MIN_FONT_SIZE, Math.round(num)));
}

export function sanitizeFontFamily(raw: string | null | undefined): string {
  if (!raw) return DEFAULT_FONT_FAMILY;
  const cleaned = raw.replace(/[;{}\r\n<>]/g, "").trim();
  return cleaned || DEFAULT_FONT_FAMILY;
}

export function loadFontPrefs(storage: Pick<Storage, "getItem"> | null | undefined = defaultStorage()): FontPrefs {
  try {
    return {
      family: sanitizeFontFamily(storage?.getItem(FONT_FAMILY_KEY)),
      size: clampFontSize(storage?.getItem(FONT_SIZE_KEY)),
    };
  } catch {
    return { family: DEFAULT_FONT_FAMILY, size: DEFAULT_FONT_SIZE };
  }
}

export function saveFontPrefs(
  prefs: FontPrefs,
  storage: Pick<Storage, "setItem"> | null | undefined = defaultStorage(),
): FontPrefs {
  const normalized: FontPrefs = {
    family: sanitizeFontFamily(prefs.family),
    size: clampFontSize(prefs.size),
  };
  try {
    storage?.setItem(FONT_FAMILY_KEY, normalized.family);
    storage?.setItem(FONT_SIZE_KEY, String(normalized.size));
  } catch {
    // Private browsing or disabled storage.
  }
  return normalized;
}

export function resetFontPrefs(
  storage: Pick<Storage, "removeItem"> | null | undefined = defaultStorage(),
): FontPrefs {
  try {
    storage?.removeItem(FONT_FAMILY_KEY);
    storage?.removeItem(FONT_SIZE_KEY);
  } catch {
    // Ignore storage failures.
  }
  return { family: DEFAULT_FONT_FAMILY, size: DEFAULT_FONT_SIZE };
}

function defaultStorage(): Storage | null {
  try {
    return typeof localStorage !== "undefined" ? localStorage : null;
  } catch {
    return null;
  }
}
