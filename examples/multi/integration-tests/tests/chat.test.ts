/**
 * `ChatService.Join` is a bidi-streaming RPC that `chat-do-worker` serves
 * over hibernating WebSockets (`connectrpc_workers::websocket`).
 * `EchoService.Collect` covers client streaming on `echo-do-worker`.
 *
 * The client is stock `@connectrpc/connect-web`, which runs client- and
 * bidi-streaming RPCs over WebSocket by itself. Nothing here knows that the
 * server is a Durable Object, except the test that evicts it mid-stream.
 */

import { afterEach, describe, expect, it } from "vitest";
import { request } from "node:http";
import { fromBinary, type MessageInitShape } from "@bufbuild/protobuf";
import { Code, ConnectError, createClient } from "@connectrpc/connect";
import { createConnectTransport } from "@connectrpc/connect-web";

import { chatUrl, echoDoUrl, mf, screenedChatUrl } from "./mf";
import { EchoService } from "../gen/multi/echo/v1/echo_pb.js";
import {
  ChatService,
  JoinResponse_Kind as Kind,
  JoinResponseSchema,
  type JoinRequestSchema,
  type JoinResponse,
} from "../gen/multi/chat/v1/chat_pb.js";

const JOIN = "multi.chat.v1.ChatService/Join";

/** Every test gets a room, and so a Durable Object, of its own. */
let rooms = 0;
const newRoom = () => `room-${++rooms}`;

/** The request side of a stream, fed by hand. */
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
  /** The worker to call, `chat-do-worker` by default. */
  url?: string;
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
      baseUrl: `${opts.url ?? chatUrl}/rooms/${room}`,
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

/** POSTs to a room through its binding, for routes that are not public. */
const postToRoom = async (room: string, path: string, body?: string) => {
  const rooms = await mf.getDurableObjectNamespace("CHAT_ROOM", "chat-do-worker");
  return rooms.getByName(room).fetch(`http://object${path}`, { method: "POST", body });
};

const expire = (room: string) => postToRoom(room, "/expire");

/** A procedure the rooms do not serve. */
const TALK = "multi.chat.v1.ChatService/Talk";

/**
 * Makes the room's streams ones that were opened for `TALK`, and evicts it,
 * as a deploy that changed the RPC it serves would.
 */
const reassign = async (room: string) => {
  expect((await postToRoom(room, "/reassign", TALK)).ok).toBe(true);
  await evict(room);
};

/** Opens a bare WebSocket that records what it receives. */
async function openRaw(url: string) {
  const ws = new WebSocket(url.replace(/^http/, "ws"), ["connectrpc.1+proto"]);
  ws.binaryType = "arraybuffer";
  const messages: (string | Uint8Array)[] = [];
  ws.onmessage = ({ data }) =>
    messages.push(typeof data === "string" ? data : new Uint8Array(data));
  const closed = new Promise<number>((resolve) => {
    ws.onclose = (event) => resolve(event.code);
  });
  await new Promise<void>((resolve, reject) => {
    ws.onopen = () => resolve();
    ws.onerror = reject;
  });
  return { ws, messages, closed };
}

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

  it("expires open and unopened calls without initiating Close", async () => {
    const room = newRoom();
    const member = await joined(room, "ada");
    // Never sends its metadata, and leaves the connection open after `S`.
    const { ws: silent, messages, closed } = await openRaw(
      `${chatUrl}/rooms/${room}/${JOIN}`,
    );
    try {
      await evict(room);
      expect((await expire(room)).ok).toBe(true);
      expect(await member.ended()).toBe(true);
      await expect.poll(() => messages).toEqual(["M[]", "S{}"]);
      await evict(room);
      // A second expiry must leave the retired socket alone.
      const next = await joined(room, "grace");
      expect((await expire(room)).ok).toBe(true);
      expect(await next.ended()).toBe(true);
      expect(messages).toEqual(["M[]", "S{}"]);
      expect(silent.readyState).toBe(WebSocket.OPEN);
    } finally {
      silent.close(1000);
    }
    expect(await closed).toBe(1000);
  });

  it("does not let a client expire a room", async () => {
    const post = async (path: string) =>
      (await fetch(chatUrl + path, { method: "POST" })).status;
    expect(await post("/expire")).toBe(404);
    // Reaches the room, which takes it for a failed handshake.
    expect(await post(`/rooms/${newRoom()}/expire`)).toBe(426);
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

  it("tells the room once when a handler's error ends a member's stream", async () => {
    const room = newRoom();
    const ada = await joined(room, "ada");
    const grace = await joined(room, "grace");
    expect(await ada.next()).toMatchObject({ kind: Kind.JOINED, from: "grace" });

    // The room refuses an empty message.
    grace.say("");
    await expect(grace.next()).rejects.toMatchObject({ code: Code.InvalidArgument });
    expect(await ada.next()).toMatchObject({ kind: Kind.LEFT, from: "grace" });
    // Had the closed socket canceled the stream again, ada would read it here.
    ada.say("bye");
    expect(await ada.next()).toMatchObject({ kind: Kind.SAID, text: "bye" });
  });

  it("can half-close, expire and cancel once with a full attachment", async () => {
    // Find the largest accepted state in workerd. The serialized size
    // includes the runtime's structured clone overhead and our bookkeeping.
    let fits = 0;
    let tooLarge = 16385;
    while (tooLarge - fits > 1) {
      const size = Math.floor((fits + tooLarge) / 2);
      const trial = join(newRoom(), { name: "x".repeat(size) });
      try {
        await trial.next();
        fits = size;
      } catch (error) {
        expect(error).toMatchObject({ code: Code.ResourceExhausted });
        tooLarge = size;
      } finally {
        trial.abort();
      }
    }
    const name = "x".repeat(fits);
    const room = newRoom();
    const expired = await joined(room, name);
    await evict(room);
    expect((await expire(room)).ok).toBe(true);
    expect(await expired.ended()).toBe(true);

    const leaving = await joined(room, name);
    leaving.end();
    expect(await leaving.ended()).toBe(true);

    const watcher = await joined(room, "watcher");
    const failing = await joined(room, name);
    expect((await watcher.next()).kind).toBe(Kind.JOINED);
    failing.say("");
    await expect(failing.next()).rejects.toMatchObject({ code: Code.InvalidArgument });
    expect(await watcher.next()).toMatchObject({ kind: Kind.LEFT, from: name });
    watcher.say("still here");
    expect((await watcher.next()).kind).toBe(Kind.SAID);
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

  it("ends a stream that was opened for a procedure it no longer serves", async () => {
    const room = newRoom();
    const old = await joined(room, "old");
    await reassign(room);

    const watcher = await joined(room, "watcher");
    old.say("hello");
    // Nor was the old stream told that the watcher joined: that would be the
    // first thing it reads.
    await expect(old.next()).rejects.toMatchObject({
      code: Code.Unimplemented,
      rawMessage: expect.stringContaining(TALK),
    });
    // Had the handler seen the message, or canceled a stream that is not its
    // own, the watcher would read that here.
    watcher.say("still here");
    expect(await watcher.next()).toMatchObject({ from: "watcher", text: "still here" });
  });

  it("does not cancel a stream that was opened for a procedure it no longer serves", async () => {
    const room = newRoom();
    const { ws, messages, closed } = await openRaw(
      `${chatUrl}/rooms/${room}/${JOIN}?name=old`,
    );
    ws.send("M[]");
    // `M`, and the member's own arrival notice.
    await expect.poll(() => messages.length).toBe(2);
    await reassign(room);

    const watcher = await joined(room, "watcher");
    ws.close(1000);
    expect(await closed).toBe(1000);
    watcher.say("still here");
    expect(await watcher.next()).toMatchObject({ from: "watcher", text: "still here" });
  });

  // The tests above evict by force, which shows that a stream survives. This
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

// The runtime delivers a socket's next message while the handler of the last
// one awaits anything but storage, and connect-web sends its messages without
// waiting for the call to be accepted.
describe("ChatService.join with handlers that await another Worker", () => {
  it("holds messages back until a slow on_open has let the stream in", async () => {
    const member = join(newRoom(), { url: screenedChatUrl, name: "slow" });
    member.say("one");
    member.say("two");
    member.end();
    expect(await member.next()).toMatchObject({ kind: Kind.JOINED, from: "slow" });
    expect(await member.next()).toMatchObject({ text: "one", sent: 1 });
    expect(await member.next()).toMatchObject({ text: "two", sent: 2 });
    expect(await member.ended()).toBe(true);
  });

  it("answers a slow message before the next one and the half-close", async () => {
    const ada = await joined(newRoom(), "ada", { url: screenedChatUrl });
    ada.say("a slow one");
    ada.say("two");
    ada.end();
    expect(await ada.next()).toMatchObject({ text: "a slow one", sent: 1 });
    expect(await ada.next()).toMatchObject({ text: "two", sent: 2 });
    expect(await ada.ended()).toBe(true);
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

  it("does not announce a departure when an empty URL name fails to join", async () => {
    const room = newRoom();
    const watcher = await joined(room, "watcher");
    const { messages } = await rawStream(`/rooms/${room}/${JOIN}?name=`, (ws) =>
      ws.send("M[]"),
    );
    expect(endError(messages[1]).code).toBe("invalid_argument");
    watcher.say("still here");
    expect((await watcher.next()).kind).toBe(Kind.SAID);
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
async function rawStream(
  path: string,
  send: (ws: WebSocket) => void | Promise<void>,
) {
  const { ws, messages, closed } = await openRaw(chatUrl + path);
  await send(ws);
  return { messages, code: await closed };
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
    const { ws, messages, closed } = await openRaw(
      `${chatUrl}/rooms/${newRoom()}/multi.chat.v1.ChatService/Leave`,
    );
    await expect.poll(() => messages.length).toBe(2);
    expect(messages[0]).toBe("M[]");
    expect(endError(messages[1]).code).toBe("unimplemented");
    // The Close is the client's to send: one it never answered would keep the
    // room awake.
    expect(ws.readyState).toBe(WebSocket.OPEN);
    ws.close(1000);
    expect(await closed).toBe(1000);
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

  it("opens with the state the object stored at the handshake", async () => {
    const room = newRoom();
    // The name is in the URL, which only the object's `fetch` sees.
    const { messages } = await rawStream(
      `/rooms/${room}/${JOIN}?name=ada`,
      async (ws) => {
        await evict(room);
        ws.send("M[]");
        ws.send("C");
      },
    );
    expect(messages).toHaveLength(3);
    const notice = (messages[1] as Uint8Array).subarray(1);
    expect(fromBinary(JoinResponseSchema, notice)).toMatchObject({
      kind: Kind.JOINED,
      from: "ada",
    });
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

describe("EchoService.collect (client streaming over a hibernating WebSocket)", () => {
  const client = createClient(EchoService, createConnectTransport({ baseUrl: echoDoUrl }));

  it("sends one response on completion", async () => {
    async function* requests() {
      yield { message: "one" };
      yield { message: "two" };
    }
    expect(await client.collect(requests())).toMatchObject({ echoed: "one, two" });
  });

  it("fails unfinished and unopened calls with the shutdown error", async () => {
    const input = pushable<{ message: string }>();
    const opened = Promise.withResolvers<void>();
    const response = client.collect(input, { onHeader: () => opened.resolve() });
    const { ws: silent, messages } = await openRaw(
      `${echoDoUrl}/multi.echo.v1.EchoService/Collect`,
    );
    try {
      await opened.promise;
      await mf.unsafeEvictDurableObject("echo-do-worker", "EchoDO", {
        name: "singleton",
        webSockets: "hibernate",
      });
      const objects = await mf.getDurableObjectNamespace("ECHO_DO");
      const rejected = expect(response).rejects.toMatchObject({
        code: Code.Unavailable,
        rawMessage: "collector shutting down",
      });
      const shutdown = await objects.getByName("singleton").fetch("http://object/shutdown", {
        method: "POST",
      });
      expect(shutdown.ok).toBe(true);
      await rejected;
      await expect.poll(() => messages.length).toBe(2);
      expect(messages[0]).toBe("M[]");
      expect(endError(messages[1])).toMatchObject({ code: "unavailable" });
      expect(silent.readyState).toBe(WebSocket.OPEN);
    } finally {
      input.end();
      silent.close(1000);
    }
  });
});
