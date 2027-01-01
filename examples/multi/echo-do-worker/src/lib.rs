//! Durable Object that serves `EchoService` over ConnectRPC.
//!
//! HTTP requests go through the generated service. Browsers can also call
//! the client-streaming `Collect` method over a hibernating WebSocket.

#![allow(refining_impl_trait)]

use std::sync::Arc;

use connectrpc::{
    ConnectError, ConnectRpcBody, ConnectRpcService, RequestContext, Response, Router as RpcRouter,
    ServiceRequest, ServiceResult, ServiceStream, Spec, StreamMessage,
};
use connectrpc_workers::websocket::{Connection, HibernatingServer, HibernatingStream, Turns};
use futures::StreamExt;
use tower::Service;
use worker::{
    Context, DurableObject, Env, HttpRequest, Request, State, WebSocket, WebSocketIncomingMessage,
    durable_object, event,
};

use multi_proto::echo::v1::{
    ECHO_SERVICE_COLLECT_SPEC, EchoRequest, EchoResponse, EchoService, EchoServiceExt,
};

const SERVED_BY: &str = "echo-do";

struct EchoImpl;

impl EchoService for EchoImpl {
    async fn echo(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, EchoRequest>,
    ) -> ServiceResult<EchoResponse> {
        Response::ok(EchoResponse {
            echoed: request.message.to_string(),
            served_by: SERVED_BY.into(),
            ..Default::default()
        })
    }

    async fn collect(
        &self,
        _ctx: RequestContext,
        mut requests: ServiceStream<StreamMessage<EchoRequest>>,
    ) -> ServiceResult<EchoResponse> {
        let mut parts = Vec::new();
        while let Some(req) = requests.next().await {
            let req = req?;
            parts.push(req.message().to_string());
        }
        Response::ok(collected(&parts))
    }
}

fn collected(parts: &[String]) -> EchoResponse {
    EchoResponse {
        echoed: parts.join(", "),
        served_by: SERVED_BY.into(),
        ..Default::default()
    }
}

#[durable_object]
pub struct EchoDO {
    state: State,
    turns: Turns,
}

impl EchoDO {
    fn server(&self) -> HibernatingServer<'_, Self> {
        HibernatingServer::new(&self.state, &self.turns, self)
    }
}

impl HibernatingStream for EchoDO {
    const SPEC: Spec = ECHO_SERVICE_COLLECT_SPEC;
    type Request = EchoRequest;
    type Response = EchoResponse;
    // Small batches only. Larger ones belong in storage under conn.id().
    type State = Vec<String>;

    async fn on_message(
        &self,
        conn: &Connection<'_, Self>,
        request: EchoRequest,
    ) -> Result<(), ConnectError> {
        let mut parts = conn.state()?.unwrap_or_default();
        parts.push(request.message);
        conn.set_state(&parts)
    }

    async fn on_client_end(&self, conn: &Connection<'_, Self>) -> Result<(), ConnectError> {
        // The one response of a client-streaming RPC also ends it.
        conn.send(&collected(&conn.state()?.unwrap_or_default()))
    }
}

impl DurableObject for EchoDO {
    fn new(state: State, _env: Env) -> Self {
        Self {
            state,
            turns: Turns::new(),
        }
    }

    async fn fetch(&self, req: Request) -> worker::Result<worker::Response> {
        if req.headers().has("Upgrade")? {
            return self.server().accept(&req);
        }
        if req.method() == worker::Method::Post && req.path() == "/shutdown" {
            // An unfinished collection has no response yet, so it can only
            // end with an error.
            self.server()
                .fail_all(&ConnectError::unavailable("collector shutting down"))?;
            return worker::Response::empty();
        }
        let http_req: HttpRequest = req.try_into()?;
        let router = Arc::new(EchoImpl).register(RpcRouter::new());
        let mut svc = ConnectRpcService::new(router);
        let http_resp: http::Response<ConnectRpcBody> = svc.call(http_req).await.unwrap();
        http_resp.try_into()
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

/// Only the RPCs are public. The internal shutdown route is for the DO
/// binding. Keep the WebSocket on the upgrade response by using worker types.
#[event(fetch, respond_with_errors)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> worker::Result<worker::Response> {
    if !req.path().starts_with("/multi.echo.v1.EchoService/") {
        return worker::Response::error("unknown service", 404);
    }
    let namespace = env.durable_object("ECHO_DO")?;
    let stub = namespace.get_by_name("singleton")?;
    stub.fetch_with_request(req).await
}
