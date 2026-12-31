/**
 * `ChatService.Join` is a bidi-streaming RPC that `chat-do-worker` serves
 * over hibernating WebSockets (`connectrpc_workers::websocket`).
 *
 * The client is stock `@connectrpc/connect-web`, which runs client- and
 * bidi-streaming RPCs over WebSocket by itself. Nothing here knows that the
 * server is a Durable Object, except the test that evicts it mid-stream.
 */

import { afterEach, describe, expect, it } from "vitest";
import { request } from "node:http";
import type { MessageInitShape } from "@bufbuild/protobuf";
import { Code, ConnectError, createClient } from "@connectrpc/connect";
import { createConnectTransport } from "@connectrpc/connect-web";

import { chatUrl, mf } from "./mf";
import {
  ChatService,
  JoinResponse_Kind as Kind,
  type JoinRequestSchema,
  type JoinResponse,
} from "../gen/multi/chat/v1/chat_pb.js";

const JOIN = "multi.chat.v1.ChatService/Join";

/** Every test gets a room, and so a Durable Object, of its own. */
let rooms = 0;
const newRoom = () => `room-${++rooms}`;

/** The request side of a bidi stream, fed by hand. */
function pushable<T>() {
  const queue: T[] = [];
  let ended = false;
  let wake: (() => void) | undefined;
  return {
    push(value: T) {
      queue.push(value);
      wake?.();
    },
    end() {
      ended = true;
      wake?.();
    },
    async *[Symbol.asyncIterator]() {
      for (;;) {
        while (queue.length > 0) {
          yield queue.shift() as T;
        }
        if (ended) {
          return;
        }
        await new Promise<void>((resolve) => (wake = resolve));
      }
    },
  };
}

const streams: AbortController[] = [];
afterEach(() => {
  for (const stream of streams.splice(0)) {
    stream.abort();
  }
});

interface JoinOptions {
  /** Sent as the `x-chat-name` request header. */
  name?: string;
  headers?: Record<string, string>;
  /** false → JSON codec, true (default) → binary protobuf. */
  useBinaryFormat?: boolean;
  timeoutMs?: number;
}

/** Calls `Join` on `room` and hands back both ends of the stream. */
function join(room: string, opts: JoinOptions = {}) {
  const client = createClient(
    ChatService,
    createConnectTransport({
      // The routing prefix picks the room; connect-web appends the procedure.
      baseUrl: `${chatUrl}/rooms/${room}`,
      useBinaryFormat: opts.useBinaryFormat ?? true,
    }),
  );
  const input = pushable<MessageInitShape<typeof JoinRequestSchema>>();
  const abort = new AbortController();
  streams.push(abort);
  const events = client
    .join(input, {
      signal: abort.signal,
      timeoutMs: opts.timeoutMs,
      headers: {
        ...(opts.name === undefined ? {} : { "x-chat-name": opts.name }),
        ...opts.headers,
      },
    })
    [Symbol.asyncIterator]();
  return {
    say: (text: string) => input.push({ text }),
    /** Half-closes: the client has no more to say. */
    end: () => input.end(),
    /** Cancels the call, as closing a browser tab would. */
    abort: () => abort.abort(),
    async next(): Promise<JoinResponse> {
      const result = await events.next();
      if (result.done) {
        throw new Error("the stream ended");
      }
      return result.value;
    },
    async ended(): Promise<boolean> {
      return (await events.next()).done === true;
    },
  };
}

/** Joins and waits for the member's own arrival notice. */
async function joined(room: string, name: string, opts: JoinOptions = {}) {
  const member = join(room, { ...opts, name });
  expect(await member.next()).toMatchObject({ kind: Kind.JOINED, from: name });
  return member;
}

const evict = (room: string) =>
  mf.unsafeEvictDurableObject("chat-do-worker", "ChatRoom", {
    name: room,
    webSockets: "hibernate",
  });

describe("ChatService.join (bidi streaming over a hibernating WebSocket)", () => {
  it("streams both ways with the stock connect-web client", async () => {
    const ada = await joined(newRoom(), "ada");

    ada.say("hello");
    expect(await ada.next()).toMatchObject({
      kind: Kind.SAID,
      from: "ada",
      text: "hello",
      sent: 1,
    });
    ada.say("世界");
    expect(await ada.next()).toMatchObject({ text: "世界", sent: 2 });

    // Half-closing ends the call cleanly: the server answers with `S{}`.
    ada.end();
    expect(await ada.ended()).toBe(true);
  });

  it("works over the JSON codec, connect-web's default", async () => {
    const ada = await joined(newRoom(), "ada", { useBinaryFormat: false });
    ada.say("json-hello");
    expect(await ada.next()).toMatchObject({
      kind: Kind.SAID,
      text: "json-hello",
      sent: 1,
    });
    ada.end();
    expect(await ada.ended()).toBe(true);
  });

  it("delivers a message to every member of the room", async () => {
    const room = newRoom();
    const ada = await joined(room, "ada");
    const grace = await joined(room, "grace");
    expect(await ada.next()).toMatchObject({ kind: Kind.JOINED, from: "grace" });

    grace.say("hi all");
    for (const member of [ada, grace]) {
      expect(await member.next()).toMatchObject({
        kind: Kind.SAID,
        from: "grace",
        text: "hi all",
      });
    }
  });

  it("keeps rooms apart", async () => {
    const ada = await joined(newRoom(), "ada");
    const grace = await joined(newRoom(), "grace");

    grace.say("anyone here?");
    expect(await grace.next()).toMatchObject({ text: "anyone here?" });
    // Had ada heard grace, that would be the next thing she reads.
    ada.say("just me");
    expect(await ada.next()).toMatchObject({ from: "ada", text: "just me" });
  });

  it("tells the room when a member leaves or cancels", async () => {
    const room = newRoom();
    const ada = await joined(room, "ada");

    const grace = await joined(room, "grace");
    expect(await ada.next()).toMatchObject({ kind: Kind.JOINED, from: "grace" });
    grace.end();
    expect(await grace.ended()).toBe(true);
    expect(await ada.next()).toMatchObject({ kind: Kind.LEFT, from: "grace" });

    // A canceled call closes the socket without a `C`; the server sees the
    // connection go and runs `on_cancel`.
    const eve = await joined(room, "eve");
    expect(await ada.next()).toMatchObject({ kind: Kind.JOINED, from: "eve" });
    eve.abort();
    expect(await ada.next()).toMatchObject({ kind: Kind.LEFT, from: "eve" });
  });

  it("carries on with the same streams after the room hibernates", async () => {
    const room = newRoom();
    const ada = await joined(room, "ada");
    const grace = await joined(room, "grace");
    expect(await ada.next()).toMatchObject({ kind: Kind.JOINED, from: "grace" });

    ada.say("one");
    expect(await ada.next()).toMatchObject({ sent: 1, handledInMemory: 1 });
    await grace.next();
    ada.say("two");
    expect(await ada.next()).toMatchObject({ sent: 2, handledInMemory: 2 });
    await grace.next();

    // Evict the object the way the runtime does when it is idle: its memory
    // goes, and its WebSockets stay connected.
    await evict(room);

    ada.say("three");
    const three = {
      kind: Kind.SAID,
      from: "ada",
      text: "three",
      // The member's own count was stored with its connection...
      sent: 3,
      // ...while the object counting in memory was built anew.
      handledInMemory: 1,
    };
    expect(await ada.next()).toMatchObject(three);
    // The roster is the set of open connections, so it survived too.
    expect(await grace.next()).toMatchObject(three);

    await evict(room);
    grace.say("four");
    expect(await ada.next()).toMatchObject({
      from: "grace",
      sent: 1,
      handledInMemory: 1,
    });
  });

  // The test above evicts by force, which shows that a stream survives. This
  // one shows that an open stream does not keep the object awake: workerd
  // hibernates an object that has been idle for ten seconds, unless a timer
  // or pending I/O holds it in memory.
  it("lets the room hibernate by itself while a stream is idle", async () => {
    const ada = await joined(newRoom(), "ada");
    ada.say("before");
    expect(await ada.next()).toMatchObject({ sent: 1, handledInMemory: 1 });

    await new Promise((resolve) => setTimeout(resolve, 12_000));

    ada.say("after");
    expect(await ada.next()).toMatchObject({ sent: 2, handledInMemory: 1 });
  });
});

describe("ChatService.join errors", () => {
  const failure = async (stream: ReturnType<typeof join>) => {
    const error = await stream.next().catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ConnectError);
    return error as ConnectError;
  };

  it("ends the call with the error a handler returns", async () => {
    // Without a name, `on_open` fails.
    const error = await failure(join(newRoom()));
    expect(error.code).toBe(Code.InvalidArgument);
    expect(error.rawMessage).toContain("x-chat-name");
  });

  it("refuses request headers that are not on the allow list", async () => {
    const error = await failure(
      join(newRoom(), { name: "ada", headers: { "x-admin": "yes" } }),
    );
    expect(error.code).toBe(Code.Internal);
    expect(error.rawMessage).toContain('"x-admin"');
  });

  it("refuses a call with a timeout, which it could not enforce", async () => {
    const error = await failure(join(newRoom(), { name: "ada", timeoutMs: 5000 }));
    expect(error.code).toBe(Code.Unimplemented);
    expect(error.rawMessage).toContain("deadlines");
  });
});

/** Sends a WebSocket handshake by hand and reports the status it gets. */
function handshake(
  path: string,
  headers: Record<string, string> = {},
): Promise<number> {
  return new Promise((resolve, reject) => {
    const req = request(`${chatUrl}${path}`, {
      headers: {
        Connection: "Upgrade",
        Upgrade: "websocket",
        "Sec-WebSocket-Version": "13",
        "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==",
        "Sec-WebSocket-Protocol": "connectrpc.1+proto",
        ...headers,
      },
    });
    req.on("response", (res) => {
      res.resume();
      resolve(res.statusCode ?? 0);
    });
    req.on("upgrade", (res, socket) => {
      socket.destroy();
      resolve(res.statusCode ?? 0);
    });
    req.on("error", reject);
    req.end();
  });
}

describe("ChatService.join handshake", () => {
  const path = `/rooms/${newRoom()}/${JOIN}`;

  it("upgrades a handshake that offers a connectrpc.1 codec", async () => {
    expect(await handshake(path)).toBe(101);
  });

  it("answers a plain HTTP request with 426", async () => {
    const res = await fetch(`${chatUrl}${path}`, {
      method: "POST",
      headers: { "content-type": "application/connect+proto" },
    });
    expect(res.status).toBe(426);
  });

  it("refuses a handshake for another subprotocol with 400", async () => {
    expect(await handshake(path, { "Sec-WebSocket-Protocol": "chat" })).toBe(400);
  });

  it("refuses a cross-origin handshake with 403", async () => {
    expect(await handshake(path, { Origin: "https://evil.test" })).toBe(403);
    // The page's own origin is the one the handshake's Host names.
    expect(await handshake(path, { Origin: chatUrl })).toBe(101);
  });
});

/**
 * Speaks the wire protocol by hand, for what a well-behaved client never
 * sends. Resolves with everything the server sent once it closes.
 */
function rawStream(path: string, send: (ws: WebSocket) => void) {
  return new Promise<{ messages: (string | Uint8Array)[]; code: number }>(
    (resolve) => {
      const ws = new WebSocket(`${chatUrl.replace(/^http/, "ws")}${path}`, [
        "connectrpc.1+proto",
      ]);
      ws.binaryType = "arraybuffer";
      const messages: (string | Uint8Array)[] = [];
      ws.addEventListener("open", () => send(ws));
      ws.addEventListener("message", (event) => {
        messages.push(
          typeof event.data === "string"
            ? event.data
            : new Uint8Array(event.data as ArrayBuffer),
        );
      });
      ws.addEventListener("close", (event) =>
        resolve({ messages, code: event.code }),
      );
    },
  );
}

/** The error of an `S` message. */
const endError = (message: string | Uint8Array | undefined) => {
  expect(typeof message).toBe("string");
  expect((message as string)[0]).toBe("S");
  return JSON.parse((message as string).slice(1)).error as {
    code: string;
    message: string;
  };
};

describe("ChatService.join wire protocol", () => {
  it("reports a procedure it does not serve in-band, where a browser can read it", async () => {
    const { messages, code } = await rawStream(
      `/rooms/${newRoom()}/multi.chat.v1.ChatService/Leave`,
      () => {},
    );
    expect(messages[0]).toBe("M[]");
    expect(endError(messages[1]).code).toBe("unimplemented");
    expect(code).toBe(1000);
  });

  it("fails a stream whose first message is not M", async () => {
    const { messages, code } = await rawStream(
      `/rooms/${newRoom()}/${JOIN}`,
      (ws) => ws.send("C"),
    );
    expect(messages[0]).toBe("M[]");
    expect(endError(messages[1]).code).toBe("internal");
    expect(code).toBe(1002);
  });

  it("fails a stream on a message that does not decode", async () => {
    const { messages, code } = await rawStream(
      `/rooms/${newRoom()}/${JOIN}`,
      (ws) => {
        ws.send('M[["x-chat-name","ada"]]');
        // Field 1 with a length that runs past the end of the message.
        ws.send(new Uint8Array([0x42, 0x0a, 0x7f]));
      },
    );
    expect(messages[0]).toBe("M[]");
    // The member's own arrival notice, a binary `B`.
    expect(messages[1]).toBeInstanceOf(Uint8Array);
    expect(endError(messages[2]).code).toBe("invalid_argument");
    expect(code).toBe(1002);
  });

  it("discards what a client sends after the stream ended", async () => {
    const { messages, code } = await rawStream(
      `/rooms/${newRoom()}/${JOIN}`,
      (ws) => {
        ws.send('M[["x-chat-name","ada"]]');
        ws.send("C");
        // Too late to matter: the `C` ended the stream.
        ws.send("C");
        ws.send(new Uint8Array([0x42]));
      },
    );
    expect(messages).toHaveLength(3);
    expect(messages[2]).toBe("S{}");
    expect(code).toBe(1000);
  });
});
