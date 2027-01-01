/**
 * Miniflare bootstrap wiring:
 *   - `gateway-worker` → `echo-worker` via a service binding (`ECHO`)
 *   - `gateway-worker` → `echo-do-worker` via a DO namespace binding (`ECHO_DO`)
 *   - `echo-do-worker` hosts the `EchoDO` Durable Object class
 *   - `chat-do-worker` hosts the `ChatRoom` Durable Object class, which
 *     serves a bidi-streaming RPC over hibernating WebSockets
 *   - `screened-chat-worker` is `chat-do-worker` again, with its optional
 *     `SCREENER` service bound to a slow `screener`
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

/**
 * `chat-do-worker` with one addition: `POST /reassign` on a room, through its
 * binding, makes every stream it holds one that was opened for the procedure
 * in the body. A deploy that changes the RPC an object serves leaves its
 * hibernating sockets like this, and miniflare cannot deploy a worker anew
 * without dropping them.
 */
function loadChatWorker() {
  const { modules } = loadWorker("chat-do-worker");
  const contents = `
    import { ChatRoom as Room } from "./index.js";
    export { default } from "./index.js";

    export class ChatRoom extends Room {
      constructor(ctx, env) {
        super(ctx, env);
        this.ctx = ctx;
      }
      async fetch(req) {
        if (req.method !== "POST" || new URL(req.url).pathname !== "/reassign") {
          return super.fetch(req);
        }
        const procedure = await req.text();
        for (const ws of this.ctx.getWebSockets()) {
          ws.serializeAttachment({ ...ws.deserializeAttachment(), procedure });
        }
        return new Response();
      }
    }
  `;
  return {
    mainModule: "reassignable.js",
    modules: {
      ...modules,
      "reassignable.js": { type: "esm" as const, contents },
    },
  };
}

/** Approves everything, but takes its time over text that says "slow". */
const screener = `
  export default {
    async fetch(req) {
      if ((await req.text()).includes("slow")) {
        await scheduler.wait(100);
      }
      return new Response();
    },
  };
`;

const compatibilityDate = "2026-04-22";

const chatManifest = loadChatWorker();

/** A worker called `name` that hosts `ChatRoom`, with `env` bound as well. */
function chatWorker(
  name: string,
  env: Record<string, { type: "worker"; worker: string }> = {},
) {
  return {
    config: {
      name,
      compatibilityDate,
      manifest: chatManifest,
      // Matches the `new_sqlite_classes` migration in wrangler.toml.
      exports: {
        ChatRoom: { type: "durable-object" as const, storage: "sqlite" as const },
      },
      env: {
        CHAT_ROOM: {
          type: "durable-object" as const,
          worker: name,
          exportName: "ChatRoom",
        },
        ...env,
      },
    },
    // connect-web opens a streaming RPC with the global `WebSocket`, which
    // takes a URL and nothing else, so this worker needs a port of its own.
    dev: { unsafeDirectSockets: [{}] },
  };
}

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
    chatWorker("chat-do-worker"),
    chatWorker("screened-chat-worker", {
      SCREENER: { type: "worker", worker: "screener" },
    }),
    {
      config: {
        name: "screener",
        compatibilityDate,
        manifest: {
          mainModule: "index.js",
          modules: { "index.js": { type: "esm", contents: screener } },
        },
      },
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
export const screenedChatUrl = await directUrl("screened-chat-worker");
export const echoDoUrl = await directUrl("echo-do-worker");
