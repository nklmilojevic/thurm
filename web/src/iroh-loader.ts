// Lazy-loaded entrypoint bundled into assets/iroh-<hash>.js. Only fetched when the user opens
// the web client with an `#iroh=<endpoint_id>` hash so Tailscale-only users pay zero bytes.
import init, { IrohWebClient, derive_endpoint_id } from "../pkg-iroh/thurm_web_iroh.js";
import type { IrohRuntime } from "./iroh-transport";

declare const __IROH_WASM_URL__: string;

let ready: Promise<IrohRuntime> | null = null;

export function loadIrohRuntime(): Promise<IrohRuntime> {
  if (!ready) {
    ready = init({ module_or_path: __IROH_WASM_URL__ })
      .then(() => ({
        derive_endpoint_id,
        IrohWebClient,
      }))
      .catch((err) => {
        // Allow retry on transient network error when fetching the WASM asset.
        ready = null;
        throw err;
      });
  }
  return ready;
}
