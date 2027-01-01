//! A chat room per Durable Object, serving `ChatService.Join` (a
//! bidi-streaming RPC) over hibernating WebSockets.
//!
//! A browser calls `Join` with a stock Connect client. The room holds every
//! member's stream open, and still leaves memory whenever the room is quiet:
//! the sockets stay connected at the edge, and the next message builds the
//! object again. So nothing about a member lives in the struct below. Who a
//! stream belongs to is stored with its connection, and the roster is simply
//! the set of open connections.
//!
//! The outer `#[event(fetch)]` handler picks the room from a routing prefix
//! (`/rooms/<room>/multi.chat.v1.ChatService/Join`) and forwards the
//! handshake to its object.

use std::cell::Cell;

use connectrpc::{ConnectError, Spec};
use connectrpc_workers::websocket::{
    Connection, HibernatingServer, HibernatingStream, Turns, WebSocketConfig,
};
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use worker::{
    Context, DurableObject, Env, Fetcher, Method, Request, RequestInit, Response, State, WebSocket,
    WebSocketIncomingMessage, durable_object, event,
};

use multi_proto::chat::v1::join_response::Kind;
use multi_proto::chat::v1::{CHAT_SERVICE_JOIN_SPEC, JoinRequest, JoinResponse};

/// The request header a member names itself with. A browser cannot set
/// headers on a WebSocket handshake, so the client sends it as metadata, and
/// the server must list it to accept it.
const NAME_HEADER: &str = "x-chat-name";

/// What a member's connection remembers across hibernation.
#[derive(Serialize, Deserialize)]
pub struct Member {
    name: String,
    /// Messages this member has sent.
    sent: u32,
    /// Whether the room was told that this member joined, and so needs to
    /// hear that they left.
    joined: bool,
}

#[durable_object]
pub struct ChatRoom {
    state: State,
    turns: Turns,
    config: WebSocketConfig,
    /// Messages handled since this instance was built. It is here to show
    /// what hibernation does to memory: it starts over, where `Member::sent`
    /// does not.
    handled: Cell<u32>,
    /// Another Worker that approves names and messages, if one is bound as
    /// `SCREENER`.
    screener: Option<Fetcher>,
}

impl ChatRoom {
    fn server(&self) -> HibernatingServer<'_, Self> {
        HibernatingServer::new(&self.state, &self.turns, self).with_config(&self.config)
    }

    /// Ask the screener, if there is one, whether the room may see `text`.
    async fn screen(&self, text: &str) -> Result<(), ConnectError> {
        let Some(screener) = &self.screener else {
            return Ok(());
        };
        let mut init = RequestInit::new();
        init.with_method(Method::Post).with_body(Some(text.into()));
        let verdict = screener
            .fetch("http://screener/", Some(init))
            .await
            .map_err(|err| ConnectError::unavailable(format!("the screener failed: {err}")))?;
        if !verdict.status().is_success() {
            return Err(ConnectError::permission_denied("the screener refused this"));
        }
        Ok(())
    }

    /// Send `event` to every member of the room, `conn`'s included while its
    /// stream is open.
    fn broadcast(conn: &Connection<'_, Self>, event: &JoinResponse) {
        // A member whose connection just dropped fails to receive; that is
        // its own stream's end, not a reason to fail this one.
        let _ = conn.send(event);
        for peer in conn.peers() {
            let _ = peer.send(event);
        }
    }
}

impl HibernatingStream for ChatRoom {
    const SPEC: Spec = CHAT_SERVICE_JOIN_SPEC;
    type Request = JoinRequest;
    type Response = JoinResponse;
    type State = Member;

    async fn on_open(
        &self,
        conn: &Connection<'_, Self>,
        headers: &HeaderMap,
    ) -> Result<(), ConnectError> {
        let name = conn
            .state()?
            // Named in the URL; see `fetch`.
            .map(|member| member.name)
            .or_else(|| Some(headers.get(NAME_HEADER)?.to_str().ok()?.to_owned()))
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                ConnectError::invalid_argument(format!("set the {NAME_HEADER} header to join"))
            })?;
        self.screen(&name).await?;
        conn.set_state(&Member {
            name: name.clone(),
            sent: 0,
            joined: true,
        })?;
        Self::broadcast(
            conn,
            &JoinResponse {
                kind: Kind::KIND_JOINED.into(),
                from: name,
                ..Default::default()
            },
        );
        Ok(())
    }

    async fn on_message(
        &self,
        conn: &Connection<'_, Self>,
        request: JoinRequest,
    ) -> Result<(), ConnectError> {
        if request.text.is_empty() {
            // This ends the member's stream, and `on_cancel` tells the room.
            return Err(ConnectError::invalid_argument("a message needs some text"));
        }
        self.screen(&request.text).await?;
        let mut member = conn
            .state()?
            .ok_or_else(|| ConnectError::internal("the connection has no member"))?;
        member.sent += 1;
        conn.set_state(&member)?;
        self.handled.set(self.handled.get() + 1);
        Self::broadcast(
            conn,
            &JoinResponse {
                kind: Kind::KIND_SAID.into(),
                from: member.name,
                text: request.text,
                sent: member.sent,
                handled_in_memory: self.handled.get(),
                ..Default::default()
            },
        );
        Ok(())
    }

    async fn on_client_end(&self, conn: &Connection<'_, Self>) -> Result<(), ConnectError> {
        // End the leaver's stream first, so that the notice goes to the
        // others only.
        conn.finish()?;
        self.on_cancel(conn).await;
        Ok(())
    }

    async fn on_cancel(&self, conn: &Connection<'_, Self>) {
        let Ok(Some(member)) = conn.state() else {
            return;
        };
        if !member.joined {
            return;
        }
        Self::broadcast(
            conn,
            &JoinResponse {
                kind: Kind::KIND_LEFT.into(),
                from: member.name,
                ..Default::default()
            },
        );
    }
}

impl DurableObject for ChatRoom {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            turns: Turns::new(),
            config: WebSocketConfig::new().with_allowed_headers([NAME_HEADER]),
            handled: Cell::new(0),
            screener: env.service("SCREENER").ok(),
        }
    }

    async fn fetch(&self, req: Request) -> worker::Result<Response> {
        // Internal, for the DO binding: the Worker below forwards only paths
        // under `/rooms/`, so no client can end a room's streams.
        if req.method() == Method::Post && req.path() == "/expire" {
            self.state.storage().set_alarm(100).await?;
            return Response::empty();
        }
        // `/rooms/<room>/…/Join?name=ada` names a member whose client sends no
        // metadata. `on_open` does not see the URL, so the name is kept here.
        let url = req.url()?;
        // An empty one names nobody, which leaves it to the header.
        match url
            .query_pairs()
            .find(|(key, _)| key == "name")
            .filter(|(_, name)| !name.is_empty())
        {
            Some((_, name)) => self.server().accept_with_state(
                &req,
                &Member {
                    name: name.into_owned(),
                    sent: 0,
                    joined: false,
                },
            ),
            None => self.server().accept(&req),
        }
    }

    async fn alarm(&self) -> worker::Result<Response> {
        self.server().finish_all()?;
        Response::empty()
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> worker::Result<()> {
        self.server().message(ws, message).await
    }

    async fn websocket_close(
        &self,
        ws: WebSocket,
        code: usize,
        reason: String,
        was_clean: bool,
    ) -> worker::Result<()> {
        self.server().close(ws, code, reason, was_clean).await
    }

    async fn websocket_error(&self, ws: WebSocket, error: worker::Error) -> worker::Result<()> {
        self.server().error(ws, error).await
    }
}

/// Routes `/rooms/<room>/…` to that room's object. The request and response
/// stay `worker` types: converting to `http` types would drop the WebSocket
/// from the `101` response.
#[event(fetch, respond_with_errors)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let url = req.url()?;
    let room = url.path_segments().and_then(|mut segments| {
        let (prefix, room) = (segments.next()?, segments.next()?);
        (prefix == "rooms" && !room.is_empty()).then(|| room.to_owned())
    });
    let Some(room) = room else {
        return Response::error("no such room; use /rooms/<room>/", 404);
    };
    let stub = env.durable_object("CHAT_ROOM")?.get_by_name(&room)?;
    stub.fetch_with_request(req).await
}
