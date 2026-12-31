//! The part that touches sockets: accepting a handshake into the
//! hibernation API, and turning the runtime's socket events into a
//! [`HibernatingStream`]'s events.
//!
//! Nothing is kept in memory between events. What a connection needs across
//! hibernation is its [`Attachment`], which the runtime stores with the
//! socket; every operation reads it first, so a stale copy is never acted on.

use std::marker::PhantomData;

use bytes::Bytes;
use connectrpc::ConnectError;
use connectrpc::codec::{self, JsonDeserialize, JsonSerialize};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use worker::{
    Method, Request, Response, ResponseBuilder, State, WebSocket, WebSocketIncomingMessage,
    WebSocketPair,
};

use super::handshake::{self, Plan};
use super::wire::{self, ClientMessage, Codec, Frame, Outgoing, WireError, close};
use super::{HibernatingStream, WebSocketConfig};

/// The tag on every socket that carries a stream, to list them by.
const TAG: &str = "connectrpc";

/// The layout of [`Attachment`]. Sockets outlive deploys, so a change to the
/// layout must still read the attachments of this one.
const ATTACHMENT_VERSION: u8 = 1;

static DEFAULT_CONFIG: WebSocketConfig = WebSocketConfig::new();

/// Where a stream is in its life (Message Ordering and Cardinality).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Upgraded; the client's `M` has not arrived.
    AwaitingMetadata,
    /// Both sides may send messages.
    Open,
    /// The client sent `C`; the server may still send.
    ClientDone,
    /// The server sent `S`, or the client is gone.
    Ended,
}

impl Phase {
    /// Whether the handler has seen the stream open and not yet end, which
    /// is also when the server may send a `B`.
    fn is_live(self) -> bool {
        matches!(self, Self::Open | Self::ClientDone)
    }
}

/// What the runtime keeps with a socket across hibernation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Attachment {
    /// [`ATTACHMENT_VERSION`]. Its presence also tells this module's sockets
    /// from any other the object accepted.
    connectrpc: u8,
    id: String,
    procedure: String,
    codec: Codec,
    phase: Phase,
    /// The handshake's headers, held only until the client's `M` arrives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    headers: Vec<(String, String)>,
    /// The handler's [`HibernatingStream::State`], as JSON. A string keeps
    /// the attachment readable when the state's type changes in a deploy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
}

impl Attachment {
    /// The attachment of one of this module's sockets, or `None` for any
    /// other socket.
    fn read(ws: &WebSocket) -> Option<Self> {
        ws.deserialize_attachment::<Self>().ok().flatten()
    }

    fn write(&self, ws: &WebSocket) -> worker::Result<()> {
        ws.serialize_attachment(self)
    }
}

/// Serves one [`HibernatingStream`] from a Durable Object.
///
/// It holds nothing but borrows, so build one wherever it is needed: in the
/// object's `fetch` for the handshake, and in each of its `websocket_*`
/// handlers. See the [module documentation](super) for the whole wiring.
pub struct HibernatingServer<'a, H> {
    state: &'a State,
    handler: &'a H,
    config: &'a WebSocketConfig,
}

impl<'a, H: HibernatingStream> HibernatingServer<'a, H> {
    /// A server for `handler`'s stream on the object that owns `state`.
    pub fn new(state: &'a State, handler: &'a H) -> Self {
        Self {
            state,
            handler,
            config: &DEFAULT_CONFIG,
        }
    }

    /// Accept the origins and client metadata `config` allows.
    #[must_use]
    pub fn with_config(mut self, config: &'a WebSocketConfig) -> Self {
        self.config = config;
        self
    }

    /// Answer a WebSocket handshake. Call it from the object's `fetch`.
    ///
    /// The response is the `101` that opens the stream, or an HTTP error for
    /// a request that is no acceptable handshake: `426` if it is not a
    /// WebSocket upgrade, `403` from a foreign origin, `400` without a
    /// `connectrpc.1` subprotocol. A handshake for another procedure, or one
    /// with a deadline, is accepted and its RPC ended at once with an error,
    /// which a browser can read where it could not read a status.
    pub fn accept(&self, req: &Request) -> worker::Result<Response> {
        let url = req.url()?;
        let mut headers = header_map(req.headers());
        if !headers.contains_key(http::header::HOST) {
            // The origin check compares against `Host`.
            let authority = match (url.host_str(), url.port()) {
                (Some(host), Some(port)) => Some(format!("{host}:{port}")),
                (Some(host), None) => Some(host.to_owned()),
                (None, _) => None,
            };
            if let Some(host) = authority.and_then(|a| HeaderValue::from_str(&a).ok()) {
                headers.insert(http::header::HOST, host);
            }
        }
        let request = handshake::Request {
            is_get: req.method() == Method::Get,
            path: url.path(),
            query: url.query(),
            headers: &headers,
        };
        match handshake::plan(self.config, H::PROCEDURE, &request) {
            Plan::Reject { status, message } => Response::error(message, status),
            Plan::Refuse { subprotocol, error } => {
                let pair = WebSocketPair::new()?;
                // This socket is done before the client has it, so it never
                // needs to hibernate, and is accepted the ordinary way. When
                // it was accepted for hibernation, workerd kept the client
                // waiting ten seconds for the connection to end after a
                // close sent ahead of the `101`.
                pair.server.accept()?;
                pair.server.send_with_str(wire::EMPTY_METADATA)?;
                pair.server.send_with_str(wire::end_stream(Some(&error)))?;
                close_socket(&pair.server, close::NORMAL);
                switching_protocols(pair.client, &subprotocol)
            }
            Plan::Accept {
                subprotocol,
                codec,
                headers,
            } => {
                let pair = WebSocketPair::new()?;
                self.state.accept_websocket_with_tags(&pair.server, &[TAG]);
                let attachment = Attachment {
                    connectrpc: ATTACHMENT_VERSION,
                    id: new_id(),
                    procedure: H::PROCEDURE.trim_start_matches('/').to_owned(),
                    codec,
                    phase: Phase::AwaitingMetadata,
                    headers,
                    state: None,
                };
                if attachment.write(&pair.server).is_err() {
                    // The runtime caps an attachment at 16 KiB; the
                    // handshake's headers are all it holds so far.
                    close_socket(&pair.server, close::INTERNAL);
                    return Response::error(
                        "the handshake's headers are too large to hold until the stream opens",
                        431,
                    );
                }
                switching_protocols(pair.client, &subprotocol)
            }
        }
    }

    /// Handle a message from a client. Call it from the object's
    /// `websocket_message`.
    pub async fn message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> worker::Result<()> {
        let Some(mut attachment) = Attachment::read(&ws) else {
            return Ok(());
        };
        // Anything a client sends after `S` is discarded, not an error.
        if attachment.phase == Phase::Ended {
            return Ok(());
        }
        let was_live = attachment.phase.is_live();
        let conn = self.connection(ws.clone(), &attachment);
        let frame = match &message {
            WebSocketIncomingMessage::String(text) => Frame::Text(text),
            WebSocketIncomingMessage::Binary(data) => Frame::Binary(data),
        };
        // No `await` separates reading the attachment from writing it back
        // below, so the write cannot undo what another event stored.
        let outcome = match (attachment.phase, wire::classify(frame, attachment.codec)) {
            (_, Err(err)) => Err(Failure::Client(err)),
            (Phase::AwaitingMetadata, Ok(ClientMessage::Metadata(metadata))) => {
                match handshake::effective_headers(self.config, &attachment.headers, metadata) {
                    Err(err) => Err(Failure::Client(err)),
                    Ok(headers) => {
                        attachment.phase = Phase::Open;
                        attachment.headers.clear();
                        attachment.write(&ws)?;
                        ws.send_with_str(wire::EMPTY_METADATA)?;
                        self.handler
                            .on_open(&conn, &headers)
                            .await
                            .map_err(Failure::Handler)
                    }
                }
            }
            (Phase::AwaitingMetadata, Ok(_)) => Err(Failure::Client(WireError::protocol(
                "the first message must be 'M'",
            ))),
            (Phase::Open, Ok(ClientMessage::Body(payload))) => {
                match decode::<H::Request>(payload, attachment.codec) {
                    Err(err) => Err(Failure::Client(WireError::undecodable(
                        err.message.unwrap_or_default(),
                    ))),
                    Ok(request) => self
                        .handler
                        .on_message(&conn, request)
                        .await
                        .map_err(Failure::Handler),
                }
            }
            (Phase::Open, Ok(ClientMessage::End)) => {
                attachment.phase = Phase::ClientDone;
                attachment.write(&ws)?;
                self.handler
                    .on_client_end(&conn)
                    .await
                    .map_err(Failure::Handler)
            }
            (Phase::Open, Ok(ClientMessage::Metadata(_))) => Err(Failure::Client(
                WireError::protocol("a second 'M' message arrived"),
            )),
            (Phase::ClientDone, Ok(_)) => Err(Failure::Client(WireError::protocol(
                "a message arrived after 'C'",
            ))),
            (Phase::Ended, Ok(_)) => Ok(()),
        };
        match outcome {
            Ok(()) => {}
            Err(Failure::Handler(error)) => end(&ws, Some(&error), close::NORMAL)?,
            Err(Failure::Client(err)) => {
                end(&ws, Some(&err.error), err.close_code)?;
                if was_live {
                    self.handler.on_cancel(&conn).await;
                }
            }
        }
        Ok(())
    }

    /// Handle a client closing its connection. Call it from the object's
    /// `websocket_close`.
    pub async fn close(
        &self,
        ws: WebSocket,
        _code: usize,
        _reason: String,
        _was_clean: bool,
    ) -> worker::Result<()> {
        let Some(canceled) = self.gone(&ws) else {
            return Ok(());
        };
        // Completes the closing handshake where the runtime does not do so
        // itself (before `web_socket_auto_reply_to_close`), and before the
        // handler runs, so that it cannot hold the handshake up. It fails
        // when this side has closed already, the usual case after `S`.
        let _ = ws.close(Some(close::NORMAL), None::<&str>);
        if let Some(conn) = canceled {
            self.handler.on_cancel(&conn).await;
        }
        Ok(())
    }

    /// Handle a failed connection. Call it from the object's
    /// `websocket_error`.
    pub async fn error(&self, ws: WebSocket, _error: worker::Error) -> worker::Result<()> {
        if let Some(Some(conn)) = self.gone(&ws) {
            self.handler.on_cancel(&conn).await;
        }
        Ok(())
    }

    /// Whether `ws` carries one of this module's streams. An object that
    /// also accepts WebSockets of its own can tell them apart with this;
    /// the event methods already ignore sockets that are not.
    pub fn owns(&self, ws: &WebSocket) -> bool {
        Attachment::read(ws).is_some()
    }

    /// The open streams of this procedure on this object, to send to from
    /// outside their own events: from an alarm, or a unary RPC.
    pub fn connections(&self) -> Vec<Connection<'a, H>> {
        connections(self.state)
    }

    /// Record that the client is gone. `None` for a socket that is not this
    /// module's. Otherwise the connection to cancel, if its stream was open:
    /// a close before `S` is a cancellation (Connection Closure).
    fn gone(&self, ws: &WebSocket) -> Option<Option<Connection<'a, H>>> {
        let mut attachment = Attachment::read(ws)?;
        if attachment.phase == Phase::Ended {
            return Some(None);
        }
        let was_live = attachment.phase.is_live();
        attachment.phase = Phase::Ended;
        attachment.headers.clear();
        // Best effort: the runtime may refuse to write to a closed socket,
        // and `Connection::peers` leaves this one out by its id anyway.
        let _ = attachment.write(ws);
        Some(was_live.then(|| self.connection(ws.clone(), &attachment)))
    }

    fn connection(&self, ws: WebSocket, attachment: &Attachment) -> Connection<'a, H> {
        Connection {
            ws,
            state: self.state,
            id: attachment.id.clone(),
            handler: PhantomData,
        }
    }
}

/// Why an event ended its stream.
enum Failure {
    /// The handler returned an error.
    Handler(ConnectError),
    /// The client broke the protocol.
    Client(WireError),
}

/// One stream: the WebSocket connection of a single RPC.
///
/// A connection is a handle. It can be kept for the length of an event, but
/// not across events, since the object may be rebuilt in between; get it
/// again from the next event, [`peers`](Self::peers), or
/// [`HibernatingServer::connections`].
pub struct Connection<'a, H> {
    ws: WebSocket,
    state: &'a State,
    id: String,
    handler: PhantomData<fn() -> H>,
}

impl<'a, H: HibernatingStream> Connection<'a, H> {
    /// An identifier unique to this connection among the object's, stable
    /// across hibernation. It is random but not a secret.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether the stream is open for [`send`](Self::send).
    pub fn is_open(&self) -> bool {
        Attachment::read(&self.ws).is_some_and(|attachment| attachment.phase.is_live())
    }

    /// Send a response message.
    ///
    /// # Errors
    ///
    /// `failed_precondition` if the stream has ended, and `unavailable` if
    /// the connection is gone. When sending to [`peers`](Self::peers), a
    /// failure concerns that peer, not the stream being handled.
    pub fn send(&self, message: &H::Response) -> Result<(), ConnectError> {
        let attachment = self.live()?;
        let payload = encode(message, attachment.codec)?;
        match wire::body(&payload, attachment.codec)? {
            Outgoing::Text(text) => self.ws.send_with_str(text),
            Outgoing::Binary(data) => self.ws.send_with_bytes(data),
        }
        .map_err(send_failed)
    }

    /// End the stream successfully. Does nothing if it has ended already.
    pub fn finish(&self) -> Result<(), ConnectError> {
        end(&self.ws, None, close::NORMAL).map_err(send_failed)
    }

    /// End the stream with `error`. Does nothing if it has ended already.
    ///
    /// Inside the stream's own events, returning the error does the same.
    pub fn fail(&self, error: &ConnectError) -> Result<(), ConnectError> {
        end(&self.ws, Some(error), close::NORMAL).map_err(send_failed)
    }

    /// What this connection remembers, or `None` if nothing was stored.
    ///
    /// # Errors
    ///
    /// `internal` if the stored state does not decode as
    /// [`HibernatingStream::State`]. Connections outlive deploys, so this
    /// happens when a deploy changed the type incompatibly.
    pub fn state(&self) -> Result<Option<H::State>, ConnectError> {
        let Some(json) = Attachment::read(&self.ws).and_then(|attachment| attachment.state) else {
            return Ok(None);
        };
        serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| ConnectError::internal(format!("stored connection state is invalid: {e}")))
    }

    /// Store what this connection remembers, replacing what was there. It
    /// survives hibernation and ends with the connection.
    ///
    /// The state is stored in the socket's attachment, which the runtime
    /// caps at 16 KiB. Keep larger data in the object's storage, under a key
    /// stored here.
    ///
    /// # Errors
    ///
    /// `resource_exhausted` if the runtime refuses the state, and
    /// `unavailable` if the connection is gone.
    pub fn set_state(&self, state: &H::State) -> Result<(), ConnectError> {
        let mut attachment = Attachment::read(&self.ws).ok_or_else(disconnected)?;
        let json = serde_json::to_string(state).map_err(|e| {
            ConnectError::internal(format!("connection state does not encode: {e}"))
        })?;
        attachment.state = Some(json);
        attachment.write(&self.ws).map_err(|e| {
            ConnectError::resource_exhausted(format!("could not store connection state: {e}"))
        })
    }

    /// The other open streams of this procedure on this object.
    pub fn peers(&self) -> Vec<Connection<'a, H>> {
        let mut peers = connections(self.state);
        peers.retain(|peer| peer.id != self.id);
        peers
    }

    /// The attachment, if the stream may send a `B`.
    fn live(&self) -> Result<Attachment, ConnectError> {
        let attachment = Attachment::read(&self.ws).ok_or_else(disconnected)?;
        if attachment.phase.is_live() {
            Ok(attachment)
        } else {
            Err(ConnectError::failed_precondition("the stream is not open"))
        }
    }
}

impl<H> std::fmt::Debug for Connection<'_, H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

fn disconnected() -> ConnectError {
    ConnectError::unavailable("the connection is gone")
}

fn send_failed(error: worker::Error) -> ConnectError {
    ConnectError::unavailable(format!("could not send to the client: {error}"))
}

/// Every stream of `H`'s procedure that is open for sending.
fn connections<'a, H: HibernatingStream>(state: &'a State) -> Vec<Connection<'a, H>> {
    let procedure = H::PROCEDURE.trim_start_matches('/');
    state
        .get_websockets_with_tag(TAG)
        .into_iter()
        .filter_map(|ws| {
            let attachment = Attachment::read(&ws)?;
            (attachment.phase.is_live() && attachment.procedure == procedure).then(|| Connection {
                ws,
                state,
                id: attachment.id,
                handler: PhantomData,
            })
        })
        .collect()
}

/// End a stream with `S` and close the connection, unless it has ended
/// already. The server's `M` goes first if the stream never opened.
fn end(ws: &WebSocket, error: Option<&ConnectError>, close_code: u16) -> worker::Result<()> {
    let Some(mut attachment) = Attachment::read(ws) else {
        return Ok(());
    };
    if attachment.phase == Phase::Ended {
        return Ok(());
    }
    let opened = attachment.phase != Phase::AwaitingMetadata;
    // Recorded before anything is sent, so that nothing can follow the `S`.
    attachment.phase = Phase::Ended;
    attachment.headers.clear();
    attachment.write(ws)?;
    if !opened {
        ws.send_with_str(wire::EMPTY_METADATA)?;
    }
    ws.send_with_str(wire::end_stream(error))?;
    close_socket(ws, close_code);
    Ok(())
}

/// Send a Close frame with `code`. The runtime refuses some codes under some
/// compatibility flags (`pedantic_wpt` narrows the range), so fall back to a
/// plain close: the outcome of the RPC is in its `S`, not in the code.
fn close_socket(ws: &WebSocket, code: u16) {
    if ws.close(Some(code), None::<&str>).is_err() {
        let _ = ws.close(None, None::<&str>);
    }
}

fn switching_protocols(client: WebSocket, subprotocol: &str) -> worker::Result<Response> {
    Ok(ResponseBuilder::new()
        .with_header("Sec-WebSocket-Protocol", subprotocol)?
        .with_websocket(client)
        .with_status(101)
        .empty())
}

/// The request's headers, without the few that `http` cannot represent.
fn header_map(headers: &worker::Headers) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers.entries() {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            map.append(name, value);
        }
    }
    map
}

fn new_id() -> String {
    // 52 bits is what a float's fraction holds.
    let part = || (worker::js_sys::Math::random() * (1u64 << 52) as f64) as u64;
    format!("{:013x}{:013x}", part(), part())
}

fn encode<M: buffa::Message + JsonSerialize>(
    message: &M,
    codec: Codec,
) -> Result<Bytes, ConnectError> {
    match codec {
        Codec::Proto => codec::encode_proto(message),
        Codec::Json => codec::encode_json(message),
    }
}

fn decode<M: buffa::Message + JsonDeserialize>(
    data: &[u8],
    codec: Codec,
) -> Result<M, ConnectError> {
    match codec {
        Codec::Proto => codec::decode_proto(data),
        Codec::Json => codec::decode_json(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_is_live_between_open_and_end() {
        assert!(!Phase::AwaitingMetadata.is_live());
        assert!(Phase::Open.is_live());
        assert!(Phase::ClientDone.is_live());
        assert!(!Phase::Ended.is_live());
    }

    #[test]
    fn an_attachment_without_optional_fields_still_reads() {
        // What a steady-state connection stores: no headers, no state.
        let attachment = Attachment {
            connectrpc: ATTACHMENT_VERSION,
            id: "abc".to_owned(),
            procedure: "chat.v1.ChatService/Join".to_owned(),
            codec: Codec::Proto,
            phase: Phase::Open,
            headers: Vec::new(),
            state: None,
        };
        let json = serde_json::to_value(&attachment).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "connectrpc": 1,
                "id": "abc",
                "procedure": "chat.v1.ChatService/Join",
                "codec": "proto",
                "phase": "open",
            })
        );
        let read: Attachment = serde_json::from_value(json).unwrap();
        assert!(read.headers.is_empty());
        assert!(read.state.is_none());
    }

    #[test]
    fn a_foreign_attachment_is_not_ours() {
        let foreign = serde_json::json!({ "user": "ada" });
        assert!(serde_json::from_value::<Attachment>(foreign).is_err());
    }
}
