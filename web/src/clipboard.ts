// OSC 52 clipboard copy with one-click user-gesture fallback when browsers block
// unprompted clipboard writes. Buffered text is kept only in memory and cleared immediately
// on copy or dismiss.

export type ClipboardDeps = {
  writeText: (text: string) => Promise<void>;
  legacyCopy?: (text: string) => boolean;
};

function defaultLegacyCopy(text: string): boolean {
  if (typeof document === "undefined") return false;
  const prev = document.activeElement as HTMLElement | null;
  const field = document.createElement("textarea");
  field.value = text;
  field.setAttribute("readonly", "");
  field.style.cssText = "position:fixed;left:0;top:0;opacity:0";
  document.body.append(field);
  field.select();
  try {
    return typeof document.execCommand === "function" && document.execCommand("copy");
  } finally {
    field.remove();
    prev?.focus?.({ preventScroll: true });
  }
}

const defaultDeps: ClipboardDeps = {
  writeText: (text) => {
    if (typeof navigator === "undefined" || !navigator.clipboard?.writeText) {
      return Promise.reject(new Error("clipboard API unavailable"));
    }
    return navigator.clipboard.writeText(text);
  },
  legacyCopy: defaultLegacyCopy,
};

export type ClipboardPromptUI = {
  show: (onCopy: () => void, onDismiss: () => void) => void;
  hide: () => void;
};

export class Osc52Fallback {
  private pendingText: string | null = null;
  private opSeq = 0;

  constructor(
    private ui: ClipboardPromptUI,
    private deps: ClipboardDeps = defaultDeps,
    private onComplete: () => void = () => {},
  ) {}

  hasPending(): boolean {
    return this.pendingText !== null;
  }

  async handleStore(text: string): Promise<"copied" | "prompt" | "empty"> {
    const seq = ++this.opSeq;
    if (!text) {
      this.clear();
      return "empty";
    }
    try {
      await this.deps.writeText(text);
      if (seq !== this.opSeq) return "copied";
      this.clear();
      return "copied";
    } catch {
      if (seq !== this.opSeq) return "prompt";
      this.pendingText = text;
      this.ui.show(
        () => {
          void this.copyPending();
        },
        () => this.dismiss(),
      );
      return "prompt";
    }
  }

  async copyPending(): Promise<boolean> {
    this.opSeq++;
    const text = this.pendingText;
    this.pendingText = null;
    this.ui.hide();
    if (!text) {
      this.onComplete();
      return false;
    }
    let copied = false;
    try {
      await this.deps.writeText(text);
      copied = true;
    } catch {
      copied = this.deps.legacyCopy ? this.deps.legacyCopy(text) : false;
    }
    this.onComplete();
    return copied;
  }

  dismiss() {
    this.clear();
    this.onComplete();
  }

  clear() {
    this.opSeq++;
    this.pendingText = null;
    this.ui.hide();
  }
}
