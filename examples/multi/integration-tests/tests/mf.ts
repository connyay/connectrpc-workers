/**
 * Miniflare bootstrap wiring:
 *   - `gateway-worker` → `echo-worker` via a service binding (`ECHO`)
 *   - `gateway-worker` → `echo-do-worker` via a DO namespace binding (`ECHO_DO`)
 *   - `echo-do-worker` hosts the `EchoDO` Durable Object class
 *   - `chat-do-worker` hosts the `ChatRoom` Durable Object class, which
 *     serves a bidi-streaming RPC over hibernating WebSockets
 *
 * Tests dispatch fetches at the gateway; its handlers internally call the
 * upstream echo services using the Rust `FetcherTransport`. The WebSocket
 * tests connect directly to the workers hosting the Durable Objects.
 */

import { Miniflare } from "miniflare";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";

const __dirname = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(__dirname, "..", "..");

/** Module manifest for a worker-build output directory. worker-build doesn't
 *  bundle: `index.js` imports `index_bg.js` and any wasm-bindgen `snippets/`,
 *  so every module in the directory has to be listed. */
function loadWorker(name: string) {
  const buildDir = resolve(repoRoot, name, "build");
  const files = readdirSync(buildDir, { recursive: true, encoding: "utf-8" });
  return {
    mainModule: "index.js",
    modules: Object.fromEntries(
      files
        .filter((file) => /\.(js|wasm)$/.test(file))
        .map((file) => {
          const contents = readFileSync(resolve(buildDir, file));
          return [
            file,
            file.endsWith(".wasm")
              ? { type: "wasm" as const, contents: new Uint8Array(contents) }
              : { type: "esm" as const, contents: contents.toString("utf-8") },
          ];
        }),
    ),
  };
}

const compatibilityDate = "2026-04-22";

export const mf = new Miniflare({
  workers: [
    {
      config: {
        name: "gateway-worker",
        compatibilityDate,
        manifest: loadWorker("gateway-worker"),
        env: {
          // The Rust gateway looks up `env.service("ECHO")`. Miniflare wires
          // that to the echo-worker registered below.
          ECHO: { type: "worker", worker: "echo-worker" },
          // DO namespace binding: the gateway calls `env.durable_object("ECHO_DO")`
          // to get a stub, which it casts to a Fetcher for FetcherTransport.
          ECHO_DO: {
            type: "durable-object",
            worker: "echo-do-worker",
            exportName: "EchoDO",
          },
        },
      },
    },
    {
      config: {
        name: "echo-worker",
        compatibilityDate,
        manifest: loadWorker("echo-worker"),
      },
    },
    {
      config: {
        name: "echo-do-worker",
        compatibilityDate,
        manifest: loadWorker("echo-do-worker"),
        // Matches the `new_classes` (KV-backed) migration in wrangler.toml.
        exports: {
          EchoDO: { type: "durable-object", storage: "legacy-kv" },
        },
        env: {
          // Local DO binding so the outer fetch handler can route into the DO.
          ECHO_DO: {
            type: "durable-object",
            worker: "echo-do-worker",
            exportName: "EchoDO",
          },
        },
      },
      dev: { unsafeDirectSockets: [{}] },
    },
    {
      config: {
        name: "chat-do-worker",
        compatibilityDate,
        manifest: loadWorker("chat-do-worker"),
        // Matches the `new_sqlite_classes` migration in wrangler.toml.
        exports: {
          ChatRoom: { type: "durable-object", storage: "sqlite" },
        },
        env: {
          CHAT_ROOM: {
            type: "durable-object",
            worker: "chat-do-worker",
            exportName: "ChatRoom",
          },
        },
      },
      // connect-web opens a streaming RPC with the global `WebSocket`, which
      // takes a URL and nothing else, so this worker needs a port of its own.
      dev: { unsafeDirectSockets: [{}] },
    },
  ],
});

// `mf.ready` resolves once the gateway (the first worker) is bound to a
// localhost port. `dispatchFetch` always targets that first worker.
export const mfUrl = (await mf.ready).toString().replace(/\/$/, "");

/** Where a worker listens, without going through the gateway. */
const directUrl = async (worker: string) =>
  (await mf.unsafeGetDirectURL(worker)).toString().replace(/\/$/, "");

export const chatUrl = await directUrl("chat-do-worker");
export const echoDoUrl = await directUrl("echo-do-worker");
