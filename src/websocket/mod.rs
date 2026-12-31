//! Connect streaming RPCs over hibernating Durable Object WebSockets.
//!
//! Browsers cannot stream a request body with `fetch`, so the Connect
//! protocol runs client- and bidi-streaming RPCs over
//! [WebSocket](https://connectrpc.com/docs/protocol#websocket-streaming), one
//! connection per RPC. This module serves that protocol from a Durable
//! Object using the [WebSocket Hibernation API], so that an object holding
//! open streams can be evicted from memory while they are idle. The
//! connections stay open at the edge, and the object is built again when the
//! next message arrives. A stock Connect client, such as
//! `@connectrpc/connect-web`, cannot tell.
//!
//! [WebSocket Hibernation API]: https://developers.cloudflare.com/durable-objects/best-practices/websockets/
//!
//! # A handler is a set of events
//!
//! Generated service traits model a streaming RPC as one `async fn` that
//! lives as long as the stream does. Hibernation discards the object's
//! memory between messages, and that future with it, so such a handler cannot
//! hibernate. Implement [`HibernatingStream`] instead: the stream's events
//! arrive as separate calls, possibly on a freshly built object. What a
//! stream must remember goes in its connection's
//! [state](Connection::set_state), which is stored with the socket and
//! survives hibernation.
//!
//! ```ignore
//! use connectrpc::ConnectError;
//! use connectrpc_workers::websocket::{Connection, HibernatingServer, HibernatingStream};
//! use worker::*;
//!
//! #[durable_object]
//! pub struct ChatRoom {
//!     state: State,
//! }
//!
//! impl HibernatingStream for ChatRoom {
//!     const PROCEDURE: &'static str = "chat.v1.ChatService/Join";
//!     type Request = JoinRequest;
//!     type Response = JoinResponse;
//!     type State = ();
//!
//!     async fn on_message(
//!         &self,
//!         conn: &Connection<'_, Self>,
//!         request: JoinRequest,
//!     ) -> Result<(), ConnectError> {
//!         let said = JoinResponse { text: request.text, ..Default::default() };
//!         conn.send(&said)?;
//!         for peer in conn.peers() {
//!             // A peer that just went away is not this stream's failure.
//!             let _ = peer.send(&said);
//!         }
//!         Ok(())
//!     }
//! }
//!
//! impl DurableObject for ChatRoom {
//!     fn new(state: State, _env: Env) -> Self {
//!         Self { state }
//!     }
//!
//!     async fn fetch(&self, req: Request) -> Result<Response> {
//!         HibernatingServer::new(&self.state, self).accept(&req)
//!     }
//!
//!     async fn websocket_message(&self, ws: WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
//!         HibernatingServer::new(&self.state, self).message(ws, message).await
//!     }
//!
//!     async fn websocket_close(&self, ws: WebSocket, code: usize, reason: String, was_clean: bool) -> Result<()> {
//!         HibernatingServer::new(&self.state, self).close(ws, code, reason, was_clean).await
//!     }
//!
//!     async fn websocket_error(&self, ws: WebSocket, error: Error) -> Result<()> {
//!         HibernatingServer::new(&self.state, self).error(ws, error).await
//!     }
//! }
//! ```
//!
//! The Worker in front of the object forwards the handshake to it with
//! `stub.fetch_with_request(req)`, using `worker::Request` and
//! `worker::Response`: converting to the `http` crate's types drops the
//! WebSocket from the `101` response. The procedure is read from the last two
//! segments of the path, so a routing prefix (`/rooms/lobby/…`) can pick the
//! object.
//!
//! # What keeps an object awake
//!
//! The object hibernates only while it has nothing pending. A timer a
//! handler leaves running (`Delay`, `setTimeout`) keeps it in memory and
//! billed, and so does a WebSocket the object opened itself. Use the
//! object's storage and alarms for anything that must happen later.
//!
//! # Limits
//!
//! - **No deadlines.** A handshake with `connect-timeout-ms` is refused with
//!   `unimplemented`, since enforcing it needs a timer. Clients must call
//!   without a timeout.
//! - **No keep-alive Pings.** A timer to send them would defeat
//!   hibernation. The runtime answers a client's Pings without waking the
//!   object.
//! - **No opening timeout.** A client that connects and never sends its
//!   metadata keeps its socket, which costs nothing while the object sleeps
//!   but counts toward the object's connection limit.
//! - **No response headers or trailers.** The server's `M` message is always
//!   empty, and only an error carries trailers.
//! - **One procedure per server.** A [`HibernatingServer`] serves the one
//!   stream of its handler; any other path is refused with `unimplemented`.
//! - **16 KiB per connection.** A connection's state shares the socket's
//!   attachment with this module's bookkeeping, and the handshake's headers
//!   are held there until the client's first message arrives.
//! - **No message size limit of its own.** The runtime's limit on a
//!   WebSocket message is the only one.
//! - **No `permessage-deflate`**, as in `connectrpc` itself.
//!
//! JSON (`connectrpc.1+json`, the default of `@connectrpc/connect-web`) is
//! served when `connectrpc` is built with its `json` feature; Protobuf
//! (`connectrpc.1+proto`) always is.

mod handshake;
mod server;
mod wire;

use connectrpc::ConnectError;
use connectrpc::codec::{JsonDeserialize, JsonSerialize};
use http::{HeaderMap, HeaderName};

pub use server::{Connection, HibernatingServer};

/// A streaming RPC served over a hibernating WebSocket, as the events of its
/// stream.
///
/// Each method is called with the stream's [`Connection`]. Between two calls
/// the Durable Object may have been evicted and built again, so nothing a
/// method needs later may live in the object's memory: keep it in the
/// connection's [state](Connection::set_state) or in the object's storage.
///
/// Returning an error from any method ends the stream with that error.
///
/// Both client-streaming and bidi-streaming RPCs fit. For a client-streaming
/// RPC, send the one response from [`on_client_end`](Self::on_client_end).
#[allow(async_fn_in_trait)] // Workers are single-threaded: no `Send` bound to promise.
pub trait HibernatingStream: Sized {
    /// The procedure this stream serves, as `package.Service/Method`.
    const PROCEDURE: &'static str;

    /// The message the client streams.
    type Request: buffa::Message + JsonDeserialize;

    /// The message the server streams.
    type Response: buffa::Message + JsonSerialize;

    /// What a connection remembers across hibernation; see
    /// [`Connection::set_state`]. Use `()` if nothing.
    type State: serde::Serialize + serde::de::DeserializeOwned;

    /// The stream opened: the client's metadata arrived and was accepted.
    ///
    /// `headers` are the RPC's request headers: those of the handshake, with
    /// the client's metadata replacing any of the same name. They are not
    /// kept after this call, so store what later events need in the
    /// connection's state.
    async fn on_open(
        &self,
        conn: &Connection<'_, Self>,
        headers: &HeaderMap,
    ) -> Result<(), ConnectError> {
        let _ = (conn, headers);
        Ok(())
    }

    /// The client sent a message.
    async fn on_message(
        &self,
        conn: &Connection<'_, Self>,
        request: Self::Request,
    ) -> Result<(), ConnectError>;

    /// The client sent its last message. The stream stays open for responses
    /// until the handler ends it.
    ///
    /// The default ends the stream successfully.
    async fn on_client_end(&self, conn: &Connection<'_, Self>) -> Result<(), ConnectError> {
        conn.finish()
    }

    /// An open stream ended without the handler ending it: the client
    /// canceled or disconnected, or broke the protocol. The connection can
    /// no longer send, but its [state](Connection::state) and
    /// [peers](Connection::peers) are still there.
    async fn on_cancel(&self, conn: &Connection<'_, Self>) {
        let _ = conn;
    }
}

/// Which handshakes and client metadata a [`HibernatingServer`] accepts.
///
/// The defaults are the safe ones: same-host origins only, and no client
/// metadata.
#[derive(Debug, Clone, Default)]
pub struct WebSocketConfig {
    allowed_origins: Vec<String>,
    allowed_headers: Vec<HeaderName>,
}

impl WebSocketConfig {
    /// The default configuration.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            allowed_origins: Vec::new(),
            allowed_headers: Vec::new(),
        }
    }

    /// Accept handshakes from these origins in addition to same-host ones.
    ///
    /// Each entry is compared with the whole `Origin` header
    /// (`scheme://host[:port]`), ignoring ASCII case. Replaces any previous
    /// list.
    ///
    /// A browser attaches the user's cookies to a WebSocket handshake and
    /// does no CORS preflight, so every origin allowed here can open an
    /// authenticated stream.
    #[must_use]
    pub fn with_allowed_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_origins = origins.into_iter().map(Into::into).collect();
        self
    }

    /// Accept these header names in a client's metadata.
    ///
    /// A browser cannot set headers on a WebSocket handshake, so a client
    /// sends its request headers in its first message. The list is empty by
    /// default, and a name that is not on it fails the RPC. Each entry is one
    /// exact name, compared ignoring ASCII case. Replaces any previous list.
    ///
    /// Listing a name the Fetch standard forbids scripts to set (`Cookie`,
    /// `Host`, `Origin`, `Sec-*`, …) or that the protocol owns (`Connect-*`,
    /// `Content-Type`) has no effect: a client may never set those.
    ///
    /// Any client can set a listed header, so do not list one your
    /// infrastructure sets to convey identity.
    ///
    /// # Panics
    ///
    /// If an entry is not a valid header name.
    #[must_use]
    pub fn with_allowed_headers<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.allowed_headers = names
            .into_iter()
            .map(|name| {
                let name = name.as_ref();
                HeaderName::from_bytes(name.as_bytes())
                    .unwrap_or_else(|_| panic!("{name:?} is not a valid header name"))
            })
            .collect();
        self
    }

    /// Whether the handshake's `Origin`, if it has one, may connect (Origin
    /// Validation). A request without one does not come from a browser page.
    fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(http::header::ORIGIN).iter();
        let Some(origin) = origins.next() else {
            return true;
        };
        // A browser sends one; with several, which one counts is ambiguous.
        if origins.next().is_some() {
            return false;
        }
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        if self
            .allowed_origins
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(origin))
        {
            return true;
        }
        headers
            .get(http::header::HOST)
            .and_then(|host| host.to_str().ok())
            .is_some_and(|host| wire::is_same_host(origin, host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers(origin: Option<&'static str>, host: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::HOST, HeaderValue::from_static(host));
        if let Some(origin) = origin {
            headers.insert(http::header::ORIGIN, HeaderValue::from_static(origin));
        }
        headers
    }

    #[test]
    fn default_origin_policy_is_same_host() {
        let config = WebSocketConfig::new();
        assert!(config.origin_allowed(&headers(None, "api.test")));
        assert!(config.origin_allowed(&headers(Some("https://api.test"), "api.test")));
        assert!(!config.origin_allowed(&headers(Some("https://evil.test"), "api.test")));
        assert!(!config.origin_allowed(&headers(Some("null"), "api.test")));
    }

    #[test]
    fn a_second_origin_header_is_refused() {
        let mut twice = headers(Some("https://api.test"), "api.test");
        twice.append(
            http::header::ORIGIN,
            HeaderValue::from_static("https://evil.test"),
        );
        assert!(!WebSocketConfig::new().origin_allowed(&twice));
    }

    #[test]
    fn allowed_origins_extend_same_host() {
        let config = WebSocketConfig::new().with_allowed_origins(["https://App.test"]);
        assert!(config.origin_allowed(&headers(Some("https://app.test"), "api.test")));
        assert!(config.origin_allowed(&headers(Some("http://api.test"), "api.test")));
        assert!(!config.origin_allowed(&headers(Some("http://app.test"), "api.test")));
    }

    #[test]
    fn allowed_headers_are_lower_cased() {
        let config = WebSocketConfig::new().with_allowed_headers(["Authorization", "x-tenant"]);
        assert_eq!(config.allowed_headers, ["authorization", "x-tenant"]);
    }

    #[test]
    #[should_panic(expected = "not a valid header name")]
    fn an_invalid_allowed_header_panics() {
        let _ = WebSocketConfig::new().with_allowed_headers(["x tenant"]);
    }
}
