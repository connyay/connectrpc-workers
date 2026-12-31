# multi: end-to-end ConnectRPC over Workers

Two Cloudflare Workers in Rust talking to each other over ConnectRPC,
wired up with the [`connectrpc-workers`](../../) crate at the root of
this repo.

## Layout

```
examples/multi/
├── proto-crate/         shared generated bindings (build.rs → connectrpc-build)
│   └── proto/multi/{echo,gateway}/v1/*.proto
├── echo-worker/         backend worker, serves EchoService
├── echo-do-worker/      Durable Object that serves EchoService
├── gateway-worker/      front worker, serves GatewayService;
│                        handler calls echo-worker via FetcherTransport
├── chat-do-worker/      a chat room per Durable Object; serves ChatService.Join
│                        (bidi streaming) over hibernating WebSockets
└── integration-tests/   vitest + miniflare, all workers + their bindings
```

## How it's wired

`gateway-worker` depends on `connectrpc-workers` (the path dep at the
workspace root) and builds a `FetcherTransport` from a service binding
declared in its `wrangler.toml`:

```rust
use connectrpc::client::ClientConfig;
use connectrpc_workers::FetcherTransport;
use multi_proto::echo::v1::EchoServiceClient;

let transport = FetcherTransport::new(env.service("ECHO")?);
let config = ClientConfig::new("http://echo/".parse()?);
let echo = EchoServiceClient::new(transport, config);
let resp = echo.echo(EchoRequest { message: "hi".into(), ..Default::default() }).await?;
```

## Bidi streaming from a browser

`chat-do-worker` serves `ChatService.Join`, a bidi-streaming RPC, with the
crate's `websocket` feature. Connect runs such RPCs over WebSocket, since a
browser's `fetch` cannot stream a request body. The room's Durable Object
accepts each stream into the WebSocket Hibernation API, so a quiet room
costs nothing: it leaves memory, its members stay connected, and the next
message builds it again.

That shapes the handler. Instead of one `async fn` per stream, `ChatRoom`
implements `HibernatingStream`, whose methods are the stream's events, and
keeps nothing about a member in the struct. A member's name lives in its
connection's state, and the roster is the set of open connections.

The client is unchanged `@connectrpc/connect-web`:

```ts
const client = createClient(
  ChatService,
  // The prefix picks the room; connect-web appends the procedure.
  createConnectTransport({ baseUrl: "https://chat.example/rooms/lobby" }),
);
for await (const event of client.join(outgoing, {
  headers: { "x-chat-name": "ada" },
})) {
  // ...
}
```

`tests/chat.test.ts` drives it that way, and evicts the object in the
middle of a stream to show the stream carrying on.

## Running the integration tests

```bash
cd examples/multi/integration-tests
npm install
npm test
```

`npm test` runs `pretest` first, which:

1. `buf generate`s the TS bindings into `gen/`
2. builds every worker via `worker-build --release` into `<worker>/build/`
3. then runs `vitest`

`tests/mf.ts` boots Miniflare with both compiled workers and a
`serviceBindings: { ECHO: "echo-worker" }` entry on the gateway. The
tests fire fetches at the gateway and assert on `upstream` to prove the
inter-service hop actually happened.

## Caveats

- Stick to `Protocol::Connect` (or `GrpcWeb`). Workers fetch subrequests
  don't expose raw HTTP/2, so gRPC's trailer requirement won't survive.
  Connect over HTTP/1.1 and GrpcWeb (trailers in body) both work.
- Each call counts as one subrequest (50 free / 1000 paid).
- Server-streaming and client-streaming should work. Bidi over a single
  fetch isn't exercised here, so verify it yourself before relying on it.
