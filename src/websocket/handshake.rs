//! What to do with a handshake request, and which headers an RPC ends up
//! with. Both are decided from plain values, so host tests cover them.

use connectrpc::ConnectError;
use http::{HeaderMap, HeaderName, HeaderValue};

use super::WebSocketConfig;
use super::wire::{self, Codec, WireError};

/// The parts of a handshake request the decision depends on.
pub(crate) struct Request<'a> {
    pub(crate) is_get: bool,
    pub(crate) path: &'a str,
    pub(crate) query: Option<&'a str>,
    pub(crate) headers: &'a HeaderMap,
}

/// How to answer a handshake (Handshake Failures and In-Band Rejections).
#[derive(Debug)]
pub(crate) enum Plan {
    /// Refuse the upgrade with an HTTP status.
    Reject { status: u16, message: String },
    /// Upgrade, and then see to the RPC.
    Upgrade {
        subprotocol: String,
        codec: Codec,
        /// The handshake headers the RPC keeps while it waits for the
        /// client's `M`, or the error that ends it at once. A browser can
        /// read an `S` message but not the status of a refused handshake, so
        /// what is wrong with the RPC itself is reported this way.
        rpc: Result<Vec<(String, String)>, ConnectError>,
    },
}

/// Decide how to answer a handshake for the stream at `procedure`
/// (`package.Service/Method`).
pub(crate) fn plan(config: &WebSocketConfig, procedure: &str, request: &Request<'_>) -> Plan {
    let reject = |status, message: &str| Plan::Reject {
        status,
        message: message.to_owned(),
    };
    if !wire::header_has_token(request.headers, http::header::UPGRADE, "websocket") {
        return reject(
            426,
            "this endpoint serves Connect streaming RPCs over WebSocket only",
        );
    }
    if !request.is_get {
        return reject(400, "a WebSocket handshake must be a GET request");
    }
    // Before anything about the procedure is revealed to a page the origin
    // policy refuses.
    if !config.origin_allowed(request.headers) {
        return reject(403, "cross-origin WebSocket handshake refused");
    }
    let Some((codec, subprotocol)) = wire::negotiate_subprotocol(request.headers) else {
        return reject(
            400,
            "Sec-WebSocket-Protocol offers no supported connectrpc.1 codec",
        );
    };
    Plan::Upgrade {
        subprotocol,
        codec,
        rpc: accept_rpc(procedure, request),
    }
}

/// The headers to keep for an RPC that may go on, or why it may not.
fn accept_rpc(
    procedure: &str,
    request: &Request<'_>,
) -> Result<Vec<(String, String)>, ConnectError> {
    let requested = procedure_of(request.path);
    if requested != Some(procedure) {
        return Err(ConnectError::unimplemented(format!(
            "this endpoint does not serve {}",
            requested.unwrap_or(request.path)
        )));
    }
    match wire::parse_timeout_param(request.query)? {
        Some(0) => {
            return Err(ConnectError::deadline_exceeded(
                "the client's deadline was zero",
            ));
        }
        // A deadline needs a timer, and a pending timer keeps the object from
        // hibernating. Refusing is honest; ignoring it would let the client
        // believe the server enforces it.
        Some(_) => {
            return Err(ConnectError::unimplemented(format!(
                "hibernating streams do not support deadlines; call without {}",
                wire::TIMEOUT_PARAM
            )));
        }
        None => {}
    }
    Ok(header_pairs(request.headers)
        .filter(|(name, _)| !wire::is_connection_header(name))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect())
}

/// Headers from their text, without the few that `http` cannot represent.
/// Any UTF-8 will do: `HeaderValue::from_str` and `to_str` refuse the
/// non-ASCII text a cookie may hold.
pub(crate) fn header_map(
    pairs: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<str>)>,
) -> HeaderMap {
    pairs
        .into_iter()
        .filter_map(|(name, value)| {
            let name = HeaderName::from_bytes(name.as_ref().as_bytes()).ok()?;
            let value = HeaderValue::from_bytes(value.as_ref().as_bytes()).ok()?;
            Some((name, value))
        })
        .collect()
}

/// The reverse of [`header_map`].
fn header_pairs(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers
        .iter()
        .filter_map(|(name, value)| Some((name.as_str(), str::from_utf8(value.as_bytes()).ok()?)))
}

/// The `Service/Method` a path names: its last two segments, so that a
/// routing prefix (`/rooms/lobby/pkg.Service/Method`) is allowed.
fn procedure_of(path: &str) -> Option<&str> {
    let mut segments = path.rmatch_indices('/');
    let (method_slash, _) = segments.next()?;
    let (service_slash, _) = segments.next()?;
    let procedure = &path[service_slash + 1..];
    let service = &path[service_slash + 1..method_slash];
    let method = &path[method_slash + 1..];
    (!service.is_empty() && !method.is_empty()).then_some(procedure)
}

/// How many refused keys an error names before it counts the rest.
const MAX_NAMED_KEYS: usize = 10;

/// The RPC's headers (Request Metadata and Allow List): the handshake's,
/// with the client's `M` metadata replacing any of the same name. A key in
/// the metadata must be on the allow list and not reserved.
pub(crate) fn effective_headers(
    config: &WebSocketConfig,
    handshake: &[(String, String)],
    metadata: &[u8],
) -> Result<HeaderMap, WireError> {
    let metadata = wire::decode_metadata(metadata)?;
    if let Some((name, _)) = metadata
        .iter()
        .find(|(name, _)| wire::is_reserved_request_key(name.as_str()))
    {
        return Err(WireError::protocol(format!(
            "metadata key {:?} is reserved and may not be set by a client",
            name.as_str()
        )));
    }
    let refused: Vec<&str> = metadata
        .iter()
        .filter(|(name, _)| !config.allowed_headers.contains(name))
        .map(|(name, _)| name.as_str())
        .collect();
    if !refused.is_empty() {
        let named: Vec<String> = refused
            .iter()
            .take(MAX_NAMED_KEYS)
            .map(|key| format!("{key:?}"))
            .collect();
        let more = match refused.len().saturating_sub(MAX_NAMED_KEYS) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        return Err(WireError::protocol(format!(
            "metadata not on the server's allow list: {}{more}",
            named.join(", ")
        )));
    }
    let mut headers = header_map(handshake.iter().map(|(name, value)| (name, value)));
    for (name, values) in metadata {
        headers.remove(&name);
        for value in values {
            headers.append(name.clone(), value);
        }
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use connectrpc::ErrorCode;

    const PROCEDURE: &str = "chat.v1.ChatService/Join";

    fn handshake_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("host", "chat.test"),
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("sec-websocket-protocol", "connectrpc.1+proto"),
            ("cookie", "session=abc"),
        ] {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        headers
    }

    fn plan_for(path: &str, query: Option<&str>, headers: &HeaderMap) -> Plan {
        let request = Request {
            is_get: true,
            path,
            query,
            headers,
        };
        plan(&WebSocketConfig::new(), PROCEDURE, &request)
    }

    fn rejected(plan: Plan) -> u16 {
        match plan {
            Plan::Reject { status, .. } => status,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    fn refused(plan: Plan) -> ConnectError {
        match plan {
            Plan::Upgrade {
                subprotocol,
                codec,
                rpc: Err(error),
            } => {
                assert_eq!(subprotocol, "connectrpc.1+proto");
                assert_eq!(codec, Codec::Proto);
                error
            }
            other => panic!("expected an in-band refusal, got {other:?}"),
        }
    }

    #[test]
    fn accepts_and_keeps_the_rpcs_headers() {
        let headers = handshake_headers();
        let Plan::Upgrade {
            subprotocol,
            codec,
            rpc: Ok(headers),
        } = plan_for("/chat.v1.ChatService/Join", None, &headers)
        else {
            panic!("expected the handshake to be accepted");
        };
        assert_eq!(subprotocol, "connectrpc.1+proto");
        assert_eq!(codec, Codec::Proto);
        // The headers that describe the connection are gone.
        let mut names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["cookie", "host"]);
    }

    #[test]
    fn a_routing_prefix_is_allowed() {
        let headers = handshake_headers();
        let plan = plan_for("/rooms/lobby/chat.v1.ChatService/Join", None, &headers);
        assert!(matches!(plan, Plan::Upgrade { rpc: Ok(_), .. }), "{plan:?}");
    }

    #[test]
    fn rejects_what_is_not_a_handshake_for_this_protocol() {
        let path = "/chat.v1.ChatService/Join";

        let mut plain = handshake_headers();
        plain.remove("upgrade");
        assert_eq!(rejected(plan_for(path, None, &plain)), 426);

        let headers = handshake_headers();
        let post = Request {
            is_get: false,
            path,
            query: None,
            headers: &headers,
        };
        assert_eq!(
            rejected(plan(&WebSocketConfig::new(), PROCEDURE, &post)),
            400
        );

        let mut other_protocol = handshake_headers();
        other_protocol.insert("sec-websocket-protocol", HeaderValue::from_static("chat"));
        assert_eq!(rejected(plan_for(path, None, &other_protocol)), 400);

        let mut cross_origin = handshake_headers();
        cross_origin.insert("origin", HeaderValue::from_static("https://evil.test"));
        assert_eq!(rejected(plan_for(path, None, &cross_origin)), 403);
    }

    #[test]
    fn an_allowed_origin_may_connect() {
        let mut headers = handshake_headers();
        headers.insert("origin", HeaderValue::from_static("https://app.test"));
        let request = Request {
            is_get: true,
            path: "/chat.v1.ChatService/Join",
            query: None,
            headers: &headers,
        };
        let config = WebSocketConfig::new().with_allowed_origins(["https://app.test"]);
        let plan = plan(&config, PROCEDURE, &request);
        assert!(matches!(plan, Plan::Upgrade { rpc: Ok(_), .. }), "{plan:?}");
    }

    #[test]
    fn another_procedure_is_refused_in_band() {
        let headers = handshake_headers();
        for path in ["/chat.v1.ChatService/Leave", "/Join", "/"] {
            let error = refused(plan_for(path, None, &headers));
            assert_eq!(error.code, ErrorCode::Unimplemented, "{path}");
        }
    }

    #[test]
    fn deadlines_are_refused_in_band() {
        let headers = handshake_headers();
        let path = "/chat.v1.ChatService/Join";
        for (query, code) in [
            ("connect-timeout-ms=5000", ErrorCode::Unimplemented),
            ("connect-timeout-ms=0", ErrorCode::DeadlineExceeded),
            ("connect-timeout-ms=soon", ErrorCode::InvalidArgument),
        ] {
            let error = refused(plan_for(path, Some(query), &headers));
            assert_eq!(error.code, code, "{query}");
        }
    }

    fn kept() -> Vec<(String, String)> {
        vec![
            ("host".to_owned(), "chat.test".to_owned()),
            ("x-tenant".to_owned(), "from-handshake".to_owned()),
        ]
    }

    #[test]
    fn metadata_replaces_handshake_headers_of_the_same_name() {
        let config = WebSocketConfig::new().with_allowed_headers(["x-tenant", "x-tag"]);
        let headers = effective_headers(
            &config,
            &kept(),
            br#"[["x-tenant","acme"],["x-tag","a","b"]]"#,
        )
        .unwrap();
        assert_eq!(headers.get("host").unwrap(), "chat.test");
        assert_eq!(
            headers.get_all("x-tenant").iter().collect::<Vec<_>>(),
            ["acme"]
        );
        assert_eq!(
            headers.get_all("x-tag").iter().collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn empty_metadata_keeps_the_handshake_headers() {
        let headers = effective_headers(&WebSocketConfig::new(), &kept(), b"[]").unwrap();
        assert_eq!(headers.get("x-tenant").unwrap(), "from-handshake");
    }

    #[test]
    fn a_handshake_header_with_non_ascii_text_is_kept() {
        let mut headers = handshake_headers();
        let cookie = "session=abc; name=José";
        headers.insert(
            "cookie",
            HeaderValue::from_bytes(cookie.as_bytes()).unwrap(),
        );
        let Plan::Upgrade {
            rpc: Ok(headers), ..
        } = plan_for("/chat.v1.ChatService/Join", None, &headers)
        else {
            panic!("expected the handshake to be accepted");
        };
        let headers = effective_headers(&WebSocketConfig::new(), &headers, b"[]").unwrap();
        assert_eq!(headers.get("cookie").unwrap().as_bytes(), cookie.as_bytes());
    }

    #[test]
    fn metadata_must_be_on_the_allow_list() {
        // Empty by default.
        let err = effective_headers(
            &WebSocketConfig::new(),
            &kept(),
            br#"[["x-tenant","acme"]]"#,
        )
        .unwrap_err();
        assert_eq!(err.error.code, ErrorCode::Internal);
        assert_eq!(err.close_code, wire::close::PROTOCOL_ERROR);
        assert!(err.error.message.unwrap().contains("\"x-tenant\""));
    }

    #[test]
    fn reserved_metadata_is_refused_even_when_listed() {
        let config = WebSocketConfig::new().with_allowed_headers(["cookie"]);
        let err =
            effective_headers(&config, &kept(), br#"[["cookie","session=stolen"]]"#).unwrap_err();
        assert!(err.error.message.unwrap().contains("reserved"));
    }
}
