//! The part that touches sockets: accepting a handshake into the
//! hibernation API, and turning the runtime's socket events into a
//! [`HibernatingStream`]'s events.
//!
//! Nothing is kept in memory between events. What a connection needs across
//! hibernation is its [`Attachment`], which the runtime stores with the
//! socket; every operation reads it first, so a stale copy is never acted on.
//! While an event is in progress, the stream's next ones wait their turn in
//! the object's [`Turns`].

use std::marker::PhantomData;

use connectrpc::codec::{self, JsonDeserialize};
use connectrpc::{ConnectError, StreamType};
use http::HeaderValue;
use serde::{Deserialize, Serialize};
use worker::{
    Method, Request, Response, ResponseBuilder, State, WebSocket, WebSocketIncomingMessage,
    WebSocketPair,
};

use super::handshake::{self, Plan};
use super::turn::Turns;
use super::wire::{self, ClientMessage, Codec, Frame, WireError, close};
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
    /// `on_open` is deciding about the stream. It may send, but the object's
    /// other streams must not reach a client it may yet turn away.
    Opening,
    /// Both sides may send messages.
    Open,
    /// The client sent `C`; the server may still send.
    // Named so that no transition grows an attachment, which may be full.
    #[serde(rename = "half")]
    ClientDone,
    /// The server sent `S`, or the client is gone.
    #[serde(rename = "end")]
    Ended,
}

impl Phase {
    /// Whether the handler has seen the stream and not yet its end, which is
    /// also when the server may send a `B`.
    fn is_live(self) -> bool {
        self == Self::Opening || self.is_open()
    }

    /// Whether `on_open` let the stream in and it has not ended.
    fn is_open(self) -> bool {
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

    /// Whether the stream is one of `H`'s. A deploy may have changed the
    /// procedure the object serves since the stream opened.
    fn serves<H: HibernatingStream>(&self) -> bool {
        self.procedure == procedure::<H>()
    }

    fn write(&self, ws: &WebSocket) -> worker::Result<()> {
        ws.serialize_attachment(self)
    }

    /// Return the previous phase only once the end is recorded. The caller
    /// can then send status or run cleanup even if delivery fails.
    fn mark_ended(&mut self, ws: &WebSocket) -> worker::Result<Phase> {
        let previous = self.phase;
        if previous != Phase::Ended {
            self.phase = Phase::Ended;
            self.headers.clear();
            self.write(ws)?;
        }
        Ok(previous)
    }
}

/// Serves one [`HibernatingStream`] from a Durable Object.
///
/// It holds nothing but borrows, so build one wherever it is needed: in the
/// object's `fetch` for the handshake, and in each of its `websocket_*`
/// handlers. See the [module documentation](super) for the whole wiring.
pub struct HibernatingServer<'a, H> {
    state: &'a State,
    turns: &'a Turns,
    handler: &'a H,
    config: &'a WebSocketConfig,
}

impl<'a, H: HibernatingStream> HibernatingServer<'a, H> {
    /// A server for `handler`'s stream on the object that owns `state`.
    ///
    /// `turns` is what keeps a stream's events in order. It has to be the
    /// same one for all of the object's events, so keep it in a field.
    pub fn new(state: &'a State, turns: &'a Turns, handler: &'a H) -> Self {
        const {
            assert!(
                matches!(
                    H::SPEC.stream_type,
                    StreamType::ClientStream | StreamType::BidiStream
                ),
                "only client- and bidi-streaming RPCs are served over WebSocket"
            );
        }
        Self {
            state,
            turns,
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
    /// `connectrpc.1` subprotocol, `503` if the object already holds all the
    /// WebSockets it can. A handshake for another procedure, or one with a
    /// deadline, is accepted and its RPC ended at once with an error, which a
    /// browser can read where it could not read a status. The client then
    /// closes the WebSocket.
    pub fn accept(&self, req: &Request) -> worker::Result<Response> {
        self.answer(req, None)
    }

    /// Answer a WebSocket handshake as [`accept`](Self::accept) does, and
    /// store `state` with the connection it opens, where
    /// [`HibernatingStream::on_open`] and every later event can read it.
    ///
    /// Use it for what `on_open` cannot see, such as the request's URL, or
    /// for what `fetch` has already worked out, such as who is calling. Until
    /// the stream opens, the state shares the socket's 16 KiB attachment with
    /// the handshake's headers; a handshake that does not fit is answered
    /// with `431`.
    pub fn accept_with_state(&self, req: &Request, state: &H::State) -> worker::Result<Response> {
        self.answer(req, Some(serde_json::to_string(state)?))
    }

    fn answer(&self, req: &Request, state: Option<String>) -> worker::Result<Response> {
        let url = req.url()?;
        let mut headers = handshake::header_map(req.headers().entries());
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
        let (subprotocol, codec, rpc) =
            match handshake::plan(self.config, procedure::<H>(), &request) {
                Plan::Reject { status, message } => return Response::error(message, status),
                Plan::Upgrade {
                    subprotocol,
                    codec,
                    rpc,
                } => (subprotocol, codec, rpc),
            };
        // A refused stream has ended already, and nothing will read its headers
        // or state.
        let (phase, headers, state, refusal) = match rpc {
            Ok(headers) => (Phase::AwaitingMetadata, headers, state, None),
            Err(error) => (Phase::Ended, Vec::new(), None, Some(error)),
        };
        let pair = WebSocketPair::new()?;
        let attachment = Attachment {
            connectrpc: ATTACHMENT_VERSION,
            id: new_id(),
            procedure: procedure::<H>().to_owned(),
            codec,
            phase,
            headers,
            state,
        };
        // The runtime caps an attachment at 16 KiB, which the handshake's
        // headers share with the handler's state. Find out before accepting
        // the socket: with no client to close it, an accepted one would keep
        // the object awake and count toward its limit.
        if attachment.write(&pair.server).is_err() {
            return Response::error(
                "the handshake is too large to hold until the stream opens",
                431,
            );
        }
        // A refused stream too: a socket accepted the ordinary way keeps the
        // object awake until the client closes it.
        //
        // This goes through the raw binding because the runtime throws once the
        // object holds all the WebSockets it can. `State`'s own method panics on
        // that, which aborts the object and with it every stream it holds.
        let accepted = self
            .state
            .as_raw()
            .accept_websocket_with_tags(pair.server.as_ref(), vec![TAG.into()]);
        if accepted.is_err() {
            return Response::error("this object can hold no more streams", 503);
        }
        if let Some(error) = refusal {
            // The client closes. It may be gone already, and a Close sent
            // ahead of the `101` has workerd hold the connection for ten
            // seconds more.
            send_end(
                &pair.server,
                Phase::AwaitingMetadata,
                &wire::end_stream(Some(&error)),
                None,
            )?;
        }
        switching_protocols(pair.client, &subprotocol)
    }

    /// Handle a message from a client. Call it from the object's
    /// `websocket_message`.
    ///
    /// It first waits for the stream's earlier events. A stream that was
    /// opened for another procedure, before a deploy changed the handler's,
    /// is ended with `unimplemented`.
    pub async fn message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> worker::Result<()> {
        let Some(Attachment { id, .. }) = Attachment::read(&ws) else {
            return Ok(());
        };
        let _turn = self.turns.wait(&id).await;
        // Read again: the events before this one have changed it.
        let Some(mut attachment) = Attachment::read(&ws) else {
            return Ok(());
        };
        // Anything a client sends after `S` is discarded, not an error.
        if attachment.phase == Phase::Ended {
            return Ok(());
        }
        if !attachment.serves::<H>() {
            let error = ConnectError::unimplemented(format!(
                "this endpoint no longer serves {}",
                attachment.procedure
            ));
            return end(&ws, &wire::end_stream(Some(&error)), Some(close::NORMAL));
        }
        let conn = self.connection(ws.clone(), &attachment);
        let frame = match &message {
            WebSocketIncomingMessage::String(text) => Frame::Text(text),
            WebSocketIncomingMessage::Binary(data) => Frame::Binary(data),
        };
        // No `await` separates reading the attachment from writing it back
        // below, so the write cannot undo what another event stored.
        let outcome = match (attachment.phase, wire::classify(frame, attachment.codec)) {
            (_, Err(err)) => Err(err),
            (Phase::AwaitingMetadata, Ok(ClientMessage::Metadata(metadata))) => {
                match handshake::effective_headers(self.config, &attachment.headers, metadata) {
                    Err(err) => Err(err),
                    Ok(headers) => {
                        attachment.phase = Phase::Opening;
                        attachment.headers.clear();
                        attachment.write(&ws)?;
                        ws.send_with_str(wire::EMPTY_METADATA)?;
                        match self.handler.on_open(&conn, &headers).await {
                            Err(err) => Err(WireError::handler(err)),
                            Ok(()) => return record_open(&ws),
                        }
                    }
                }
            }
            (Phase::AwaitingMetadata, Ok(_)) => {
                Err(WireError::protocol("the first message must be 'M'"))
            }
            // Only if the object was lost during `on_open`, which then never
            // let the stream in.
            (Phase::Opening, Ok(_)) => Err(WireError::handler(ConnectError::unavailable(
                "the stream was interrupted while it opened",
            ))),
            (Phase::Open, Ok(ClientMessage::Body(payload))) => {
                match decode::<H::Request>(payload, attachment.codec) {
                    Err(err) => Err(WireError::undecodable(err.message.unwrap_or_default())),
                    Ok(request) => self
                        .handler
                        .on_message(&conn, request)
                        .await
                        .map_err(WireError::handler),
                }
            }
            (Phase::Open, Ok(ClientMessage::End)) => {
                attachment.phase = Phase::ClientDone;
                attachment.write(&ws)?;
                self.handler
                    .on_client_end(&conn)
                    .await
                    .map_err(WireError::handler)
            }
            (Phase::Open, Ok(ClientMessage::Metadata(_))) => {
                Err(WireError::protocol("a second 'M' message arrived"))
            }
            (Phase::ClientDone, Ok(_)) => Err(WireError::protocol("a message arrived after 'C'")),
            (Phase::Ended, Ok(_)) => Ok(()),
        };
        let Err(WireError { error, close_code }) = outcome else {
            return Ok(());
        };
        // Read only now: the handler may have ended the stream before it
        // failed, and the client may have left while it ran. Neither is
        // canceled here, so no stream is canceled twice.
        let previous = record_end(&ws)?;
        let delivery = send_end(
            &ws,
            previous,
            &wire::end_stream(Some(&error)),
            Some(close_code),
        );
        if previous.is_live() {
            self.handler.on_cancel(&conn).await;
        }
        delivery
    }

    /// Handle a client closing its connection. Call it from the object's
    /// `websocket_close`.
    pub async fn close(
        &self,
        ws: WebSocket,
        _code: usize,
        _reason: String,
        was_clean: bool,
    ) -> worker::Result<()> {
        self.gone(ws, was_clean).await;
        Ok(())
    }

    /// Handle a failed connection. Call it from the object's
    /// `websocket_error`.
    pub async fn error(&self, ws: WebSocket, _error: worker::Error) -> worker::Result<()> {
        self.gone(ws, false).await;
        Ok(())
    }

    /// Record that the client is gone, and cancel its stream if the handler
    /// knows it: a close before `S` is a cancellation (Connection Closure).
    async fn gone(&self, ws: WebSocket, was_clean: bool) {
        let Some(mut attachment) = Attachment::read(&ws) else {
            return;
        };
        let was_live = attachment.phase.is_live() && attachment.serves::<H>();
        // Before waiting for a turn, so that a method in progress can tell.
        // Best effort: the runtime may refuse to write to a closed socket,
        // and `Connection::peers` leaves this one out by its id anyway.
        let _ = attachment.mark_ended(&ws);
        // Reply before the handler runs, including when this side ended the
        // stream with only `S`. An unclean disconnect has no Close to
        // acknowledge.
        if was_clean {
            let _ = ws.close(Some(close::NORMAL), None::<&str>);
        }
        if was_live {
            let conn = self.connection(ws, &attachment);
            // The event in progress may be setting up what `on_cancel` cleans
            // up.
            let _turn = self.turns.wait(conn.id()).await;
            self.handler.on_cancel(&conn).await;
        }
    }

    /// Whether `ws` carries one of this module's streams. An object that
    /// also accepts WebSockets of its own can tell them apart with this;
    /// the event methods already ignore sockets that are not.
    pub fn owns(&self, ws: &WebSocket) -> bool {
        Attachment::read(ws).is_some()
    }

    /// The open streams of this procedure on this object, to send to from
    /// outside their own events: from an alarm, or a unary RPC. One that is
    /// still in [`HibernatingStream::on_open`] is not among them.
    pub fn connections(&self) -> Vec<Connection<'a, H>> {
        connections(self.state)
    }

    /// End every stream of this procedure successfully, including calls
    /// still waiting for client metadata, which [`connections`] leaves out.
    /// Use it to retire a bidi stream from an alarm or a unary RPC. An open
    /// client stream has no response to succeed with, so it fails with
    /// `internal`; use [`fail_all`](Self::fail_all) to choose the error.
    ///
    /// As with [`Connection::finish`] outside a stream's own event, the
    /// client closes the WebSocket. The attachment marks each stream ended
    /// across hibernation, even if its peer never reads the final message.
    /// Delivery is best effort per socket, and `on_cancel` is not called.
    ///
    /// # Errors
    ///
    /// Returns the first attachment error after attempting every socket.
    /// A retry skips streams already marked ended.
    ///
    /// [`connections`]: Self::connections
    pub fn finish_all(&self) -> worker::Result<()> {
        self.end_all(&finish_status(H::SPEC.stream_type))
    }

    /// End every stream of this procedure with the same error, including
    /// calls still waiting for client metadata.
    ///
    /// Delivery, cleanup and errors are as for [`finish_all`](Self::finish_all).
    pub fn fail_all(&self, error: &ConnectError) -> worker::Result<()> {
        self.end_all(&wire::end_stream(Some(error)))
    }

    fn end_all(&self, status: &str) -> worker::Result<()> {
        let mut result = Ok(());
        for ws in self.state.get_websockets_with_tag(TAG) {
            // Keep the first failure, but attempt the rest of the sockets.
            result = result.and(end_for::<H>(&ws, status));
        }
        result
    }

    fn connection(&self, ws: WebSocket, attachment: &Attachment) -> Connection<'a, H> {
        Connection {
            ws,
            state: self.state,
            id: attachment.id.clone(),
            in_event: true,
            handler: PhantomData,
        }
    }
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
    /// Whether this is the socket whose event is being handled. Only that
    /// peer has just been heard from, so only it is sent a Close: one that
    /// a vanished peer never answers keeps the object awake.
    in_event: bool,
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

    /// Send a response message. A client-streaming RPC has only one, so
    /// sending it also ends the stream successfully. The WebSocket is then
    /// closed as for [`finish`](Self::finish).
    ///
    /// # Errors
    ///
    /// `failed_precondition` if the stream has ended, and `unavailable` if
    /// the connection is gone. When sending to [`peers`](Self::peers), a
    /// failure concerns that peer, not the stream being handled.
    pub fn send(&self, message: &H::Response) -> Result<(), ConnectError> {
        match self.live()?.codec {
            Codec::Proto => self.ws.send_with_bytes(wire::proto_body(message)?),
            Codec::Json => {
                let json = codec::encode_json(message)?;
                self.ws.send_with_str(wire::json_body(&json)?)
            }
        }
        .map_err(send_failed)?;
        if H::SPEC.stream_type == StreamType::ClientStream {
            self.end(&wire::end_stream(None))?;
        }
        Ok(())
    }

    /// End the stream successfully. Does nothing if it has ended already.
    /// A client stream ends with its response, so one that is still open has
    /// none to succeed with: the client gets an `internal` error.
    ///
    /// Inside the stream's own events this also closes the WebSocket. On a
    /// handle from [`peers`](Self::peers) or
    /// [`HibernatingServer::connections`] the client closes it instead: that
    /// peer may be gone, and a Close it never answers keeps the object awake.
    pub fn finish(&self) -> Result<(), ConnectError> {
        self.end(&finish_status(H::SPEC.stream_type))
    }

    /// End the stream with `error`. Does nothing if it has ended already.
    /// The WebSocket is closed as for [`finish`](Self::finish).
    ///
    /// Inside the stream's own events, returning the error does the same and
    /// then calls [`HibernatingStream::on_cancel`].
    pub fn fail(&self, error: &ConnectError) -> Result<(), ConnectError> {
        self.end(&wire::end_stream(Some(error)))
    }

    fn end(&self, status: &str) -> Result<(), ConnectError> {
        let close_code = self.in_event.then_some(close::NORMAL);
        end(&self.ws, status, close_code).map_err(send_failed)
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

    /// The other open streams of this procedure on this object. One that is
    /// still in [`on_open`](HibernatingStream::on_open) is not among them.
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

/// `H`'s procedure as attachments store it.
fn procedure<H: HibernatingStream>() -> &'static str {
    H::SPEC.procedure.trim_start_matches('/')
}

/// The `S` message of a stream that its handler ends without an error.
/// [`Connection::send`] ends a client stream along with its one response, so
/// one that is still open has none, and cannot succeed.
fn finish_status(stream_type: StreamType) -> String {
    let no_response = (stream_type == StreamType::ClientStream)
        .then(|| ConnectError::internal("the stream ended without a response"));
    wire::end_stream(no_response.as_ref())
}

/// Every stream of `H`'s procedure that `on_open` let in and has not ended.
fn connections<'a, H: HibernatingStream>(state: &'a State) -> Vec<Connection<'a, H>> {
    state
        .get_websockets_with_tag(TAG)
        .into_iter()
        .filter_map(|ws| {
            let attachment = Attachment::read(&ws)?;
            (attachment.phase.is_open() && attachment.serves::<H>()).then(|| Connection {
                ws,
                state,
                id: attachment.id,
                in_event: false,
                handler: PhantomData,
            })
        })
        .collect()
}

/// Record that `on_open` let the stream in, unless it has ended since.
fn record_open(ws: &WebSocket) -> worker::Result<()> {
    if let Some(mut attachment) = ws.deserialize_attachment::<Attachment>()?
        && attachment.phase == Phase::Opening
    {
        attachment.phase = Phase::Open;
        attachment.write(ws)?;
    }
    Ok(())
}

fn record_end(ws: &WebSocket) -> worker::Result<Phase> {
    match ws.deserialize_attachment::<Attachment>()? {
        Some(mut attachment) => attachment.mark_ended(ws),
        None => Ok(Phase::Ended),
    }
}

/// End a stream with `status`, unless it has ended already.
fn end(ws: &WebSocket, status: &str, close_code: Option<u16>) -> worker::Result<()> {
    let previous = record_end(ws)?;
    send_end(ws, previous, status, close_code)
}

fn end_for<H: HibernatingStream>(ws: &WebSocket, status: &str) -> worker::Result<()> {
    if let Some(mut attachment) = ws.deserialize_attachment::<Attachment>()?
        && attachment.serves::<H>()
    {
        let previous = attachment.mark_ended(ws)?;
        // An unreachable peer must not block retirement of the object.
        let _ = send_end(ws, previous, status, None);
    }
    Ok(())
}

/// Send `S` exactly once, preceded by `M` if the stream never opened.
/// Without a close code the client initiates the closing handshake.
fn send_end(
    ws: &WebSocket,
    previous: Phase,
    status: &str,
    close_code: Option<u16>,
) -> worker::Result<()> {
    if previous == Phase::Ended {
        return Ok(());
    }
    if previous == Phase::AwaitingMetadata {
        ws.send_with_str(wire::EMPTY_METADATA)?;
    }
    ws.send_with_str(status)?;
    if let Some(code) = close_code {
        close_socket(ws, code);
    }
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

fn new_id() -> String {
    // 52 bits is what a float's fraction holds.
    let part = || (worker::js_sys::Math::random() * (1u64 << 52) as f64) as u64;
    format!("{:013x}{:013x}", part(), part())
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
        assert!(Phase::Opening.is_live());
        assert!(Phase::Open.is_live());
        assert!(Phase::ClientDone.is_live());
        assert!(!Phase::Ended.is_live());
    }

    #[test]
    fn a_stream_is_open_only_once_the_handler_let_it_in() {
        assert!(!Phase::AwaitingMetadata.is_open());
        assert!(!Phase::Opening.is_open());
        assert!(Phase::Open.is_open());
        assert!(Phase::ClientDone.is_open());
        assert!(!Phase::Ended.is_open());
    }

    #[test]
    fn changing_phase_never_needs_more_attachment_space() {
        let phases = [
            Phase::AwaitingMetadata,
            Phase::Opening,
            Phase::Open,
            Phase::ClientDone,
            Phase::Ended,
        ];
        let lengths = phases.map(|phase| serde_json::to_string(&phase).unwrap().len());
        assert!(lengths.windows(2).all(|pair| pair[0] >= pair[1]));
    }

    #[test]
    fn a_client_stream_cannot_finish_without_its_response() {
        assert_eq!(finish_status(StreamType::BidiStream), "S{}");
        let status = finish_status(StreamType::ClientStream);
        assert!(status.contains(r#""code":"internal""#), "{status}");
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
