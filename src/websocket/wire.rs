//! The Connect WebSocket wire format: message markers, metadata, and the
//! handshake's subprotocol, timeout and origin rules.
//!
//! Nothing here touches a socket, so all of it runs in host tests. Section
//! names in comments are those of the protocol's "WebSocket Streaming RPCs"
//! chapter.

use std::collections::HashSet;

use buffa::{Message, SizeCache, checked_encode_size};
use connectrpc::codec::CodecFormat;
use connectrpc::{ConnectError, ErrorCode};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

/// The message codec a handshake selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Codec {
    Proto,
    Json,
}

/// What every subprotocol token of this protocol version starts with; the
/// codec name follows.
const SUBPROTOCOL_PREFIX: &str = "connectrpc.1+";

/// The query parameter that carries a client's deadline.
pub(crate) const TIMEOUT_PARAM: &str = "connect-timeout-ms";

/// The longest deadline the parameter can carry, in digits.
const MAX_TIMEOUT_DIGITS: usize = 10;

/// The server's `M` message when it has no response headers to send.
pub(crate) const EMPTY_METADATA: &str = "M[]";

/// Close codes a server sends (Connection Closure).
pub(crate) mod close {
    pub(crate) const NORMAL: u16 = 1000;
    pub(crate) const PROTOCOL_ERROR: u16 = 1002;
    pub(crate) const TOO_LARGE: u16 = 1009;
    pub(crate) const INTERNAL: u16 = 1011;
}

/// Why a stream fails: the error its `S` reports and the close code that
/// follows.
#[derive(Debug)]
pub(crate) struct WireError {
    pub(crate) error: ConnectError,
    pub(crate) close_code: u16,
}

impl WireError {
    /// An error the handler returned. The protocol was kept, so it closes
    /// normally.
    pub(crate) fn handler(error: ConnectError) -> Self {
        Self {
            error,
            close_code: close::NORMAL,
        }
    }

    /// A protocol error, reported as `internal` (Protocol Errors).
    pub(crate) fn protocol(message: impl Into<String>) -> Self {
        Self {
            error: ConnectError::internal(message),
            close_code: close::PROTOCOL_ERROR,
        }
    }

    /// A `B` payload that did not decode. It closes like any protocol error
    /// but is reported as `invalid_argument`, as over HTTP.
    pub(crate) fn undecodable(message: impl Into<String>) -> Self {
        Self {
            error: ConnectError::invalid_argument(message),
            close_code: close::PROTOCOL_ERROR,
        }
    }

    fn too_large(message: impl Into<String>) -> Self {
        Self {
            error: ConnectError::new(ErrorCode::ResourceExhausted, message),
            close_code: close::TOO_LARGE,
        }
    }
}

// ============================================================================
// Messages
// ============================================================================

/// A WebSocket data message as the runtime delivers it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Frame<'a> {
    Text(&'a str),
    Binary(&'a [u8]),
}

/// A client's message with its marker removed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClientMessage<'a> {
    /// `M`: the request metadata, as JSON.
    Metadata(&'a [u8]),
    /// `B`: one request message in the stream's codec.
    Body(&'a [u8]),
    /// `C`: the client has sent its last message.
    End,
}

/// Read the marker of a client's message and check every rule that needs no
/// connection state (WebSocket-Message): a known marker, one a client may
/// send, in the frame type its marker and the codec call for, with a payload
/// only where one belongs.
pub(crate) fn classify(frame: Frame<'_>, codec: Codec) -> Result<ClientMessage<'_>, WireError> {
    let (data, binary) = match frame {
        Frame::Text(text) => (text.as_bytes(), false),
        Frame::Binary(data) => (data, true),
    };
    let Some((&marker, payload)) = data.split_first() else {
        return Err(WireError::protocol("empty message has no marker"));
    };
    let message = match marker {
        b'M' => ClientMessage::Metadata(payload),
        b'B' => ClientMessage::Body(payload),
        b'C' => ClientMessage::End,
        b'S' => return Err(WireError::protocol("marker 'S' is sent only by a server")),
        other => return Err(WireError::protocol(format!("unknown marker 0x{other:02x}"))),
    };
    // Only a Protobuf body is binary; everything else is JSON or empty.
    let want_binary = marker == b'B' && codec == Codec::Proto;
    if binary != want_binary {
        let name = |binary| if binary { "binary" } else { "text" };
        return Err(WireError::protocol(format!(
            "'{}' message arrived in a {} frame; expected a {} frame",
            marker as char,
            name(binary),
            name(want_binary),
        )));
    }
    match message {
        ClientMessage::Metadata([]) => Err(WireError::protocol("'M' message has no JSON payload")),
        ClientMessage::End if !payload.is_empty() => {
            Err(WireError::protocol("'C' message carries a payload"))
        }
        message => Ok(message),
    }
}

/// The `B` message for a response in Protobuf, to send in a binary frame. The
/// response is encoded straight behind its marker, so that a large one is not
/// copied to make room for it.
pub(crate) fn proto_body(response: &impl Message) -> Result<Vec<u8>, ConnectError> {
    let mut sizes = SizeCache::new();
    let size = checked_encode_size(response.compute_size(&mut sizes)).map_err(|e| {
        ConnectError::resource_exhausted(format!("the message is too large to send: {e}"))
    })?;
    let mut data = Vec::with_capacity(size as usize + 1);
    data.push(b'B');
    response.write_to(&mut sizes, &mut data);
    Ok(data)
}

/// The `B` message for a response encoded as JSON, to send in a text frame.
pub(crate) fn json_body(response: &[u8]) -> Result<String, ConnectError> {
    let json = std::str::from_utf8(response)
        .map_err(|_| ConnectError::internal("a JSON message is not valid UTF-8"))?;
    Ok(format!("B{json}"))
}

/// The `S` message that ends a stream: `S{}` on success, or the error with
/// its trailers as metadata (Error and EndStreamResponse). `connect-` trailer
/// keys are left out, since a server must not send them.
pub(crate) fn end_stream(error: Option<&ConnectError>) -> String {
    let Some(error) = error else {
        return "S{}".to_owned();
    };
    let mut end = serde_json::Map::new();
    let code = serde_json::json!({ "code": error.code.as_str() });
    end.insert(
        "error".to_owned(),
        serde_json::to_value(error).unwrap_or(code),
    );
    let mut metadata = serde_json::Map::new();
    for name in error.trailers().keys() {
        if name.as_str().starts_with("connect-") {
            continue;
        }
        let values: Vec<serde_json::Value> = error
            .trailers()
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| serde_json::Value::String(value.to_owned()))
            .collect();
        if !values.is_empty() {
            metadata.insert(name.as_str().to_owned(), serde_json::Value::Array(values));
        }
    }
    if !metadata.is_empty() {
        end.insert("metadata".to_owned(), serde_json::Value::Object(metadata));
    }
    format!("S{}", serde_json::Value::Object(end))
}

// ============================================================================
// Request metadata
// ============================================================================

/// The largest `M` payload read. Nothing in the protocol sets this; it bounds
/// what a peer can make the parser allocate, and is far above any real
/// header set.
const MAX_METADATA_BYTES: usize = 64 * 1024;

/// The most values an `M` message may carry, which keeps a `HeaderMap` built
/// from it well inside its capacity.
const MAX_METADATA_VALUES: usize = 1024;

/// One metadata key with its values, in the order sent.
pub(crate) type MetadataEntry = (HeaderName, Vec<HeaderValue>);

/// Decode the payload of a client's `M` message (WebSocket-Metadata): a JSON
/// array of `[key, value, ...]` entries, each key a lower-case field name
/// that appears once and has at least one value.
pub(crate) fn decode_metadata(payload: &[u8]) -> Result<Vec<MetadataEntry>, WireError> {
    if payload.len() > MAX_METADATA_BYTES {
        return Err(WireError::too_large(format!(
            "metadata is {} bytes; at most {MAX_METADATA_BYTES} are read",
            payload.len()
        )));
    }
    let raw: Vec<Vec<String>> = serde_json::from_slice(payload).map_err(|e| {
        WireError::protocol(format!("metadata is not an array of string arrays: {e}"))
    })?;
    let values: usize = raw.iter().map(|entry| entry.len().saturating_sub(1)).sum();
    if values > MAX_METADATA_VALUES {
        return Err(WireError::too_large(format!(
            "metadata has {values} values; at most {MAX_METADATA_VALUES} are allowed"
        )));
    }
    let mut seen = HashSet::with_capacity(raw.len());
    let mut entries = Vec::with_capacity(raw.len());
    for entry in raw {
        let mut parts = entry.into_iter();
        let Some(key) = parts.next() else {
            return Err(WireError::protocol("metadata entry is empty"));
        };
        if key.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(WireError::protocol(format!(
                "metadata key {key:?} is not lower-case"
            )));
        }
        let name = HeaderName::from_bytes(key.as_bytes())
            .map_err(|_| WireError::protocol(format!("invalid metadata key {key:?}")))?;
        if !seen.insert(name.clone()) {
            return Err(WireError::protocol(format!(
                "metadata key {key:?} appears in more than one entry"
            )));
        }
        let values = parts
            .map(|value| metadata_value(&value))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| WireError::protocol(format!("invalid metadata value for {key:?}")))?;
        if values.is_empty() {
            return Err(WireError::protocol(format!(
                "metadata key {key:?} has no values"
            )));
        }
        entries.push((name, values));
    }
    Ok(entries)
}

/// A metadata value: visible ASCII, space and tab, with the space and tab
/// around it removed.
fn metadata_value(value: &str) -> Option<HeaderValue> {
    let printable = value
        .bytes()
        .all(|b| b == b'\t' || (b' '..=b'~').contains(&b));
    if !printable {
        return None;
    }
    HeaderValue::from_str(value.trim_matches([' ', '\t'])).ok()
}

/// Request headers the Fetch standard keeps scripts from setting. A client
/// may not set them in its `M` message either, whatever the allow list says.
const FORBIDDEN_REQUEST_HEADERS: &[&str] = &[
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
    "x-http-method",
    "x-http-method-override",
    "x-method-override",
];

/// Whether a client may never set `name` (lower-case) in its `M` message
/// (Request Metadata and Allow List).
pub(crate) fn is_reserved_request_key(name: &str) -> bool {
    FORBIDDEN_REQUEST_HEADERS.contains(&name)
        || is_protocol_header(name)
        || name.starts_with("proxy-")
        || name.starts_with("sec-")
}

/// Whether the protocol itself owns `name` (lower-case).
fn is_protocol_header(name: &str) -> bool {
    name.starts_with("connect-") || matches!(name, "content-type" | "content-encoding")
}

/// Whether a handshake header describes the connection instead of the RPC,
/// so that it is no part of the RPC's headers.
pub(crate) fn is_connection_header(name: &str) -> bool {
    is_protocol_header(name)
        || matches!(
            name,
            "connection" | "upgrade" | "content-length" | "transfer-encoding"
        )
        || name.starts_with("sec-websocket-")
}

// ============================================================================
// Handshake
// ============================================================================

/// Pick the codec for a handshake (WebSocket-Response): the first offered
/// token whose codec this build supports. Tokens match case-sensitively, and
/// the one chosen is returned exactly as offered, for the server to echo.
///
/// JSON is supported when `connectrpc` is built with its `json` feature.
pub(crate) fn negotiate_subprotocol(headers: &HeaderMap) -> Option<(Codec, String)> {
    headers
        .get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find_map(|token| Some((supported_codec(token)?, token.to_owned())))
}

fn supported_codec(token: &str) -> Option<Codec> {
    match CodecFormat::from_codec(token.strip_prefix(SUBPROTOCOL_PREFIX)?)? {
        CodecFormat::Proto => Some(Codec::Proto),
        CodecFormat::Json => Some(Codec::Json),
        _ => None,
    }
}

/// Whether a comma-separated header holds `token`, ignoring case.
pub(crate) fn header_has_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(token))
}

/// Read the `connect-timeout-ms` query parameter (Deadlines and Keepalive),
/// in milliseconds. `Ok(None)` when absent; `invalid_argument` for anything
/// but one to ten decimal digits, or for a repeated parameter.
pub(crate) fn parse_timeout_param(query: Option<&str>) -> Result<Option<u64>, ConnectError> {
    let mut found = None;
    for pair in query.unwrap_or_default().split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key != TIMEOUT_PARAM {
            continue;
        }
        if found.is_some() {
            return Err(ConnectError::invalid_argument(format!(
                "{TIMEOUT_PARAM} appears more than once"
            )));
        }
        let digits = !value.is_empty()
            && value.len() <= MAX_TIMEOUT_DIGITS
            && value.bytes().all(|b| b.is_ascii_digit());
        let millis = digits.then(|| value.parse::<u64>().ok()).flatten();
        let Some(millis) = millis else {
            return Err(ConnectError::invalid_argument(format!(
                "invalid {TIMEOUT_PARAM} value {value:?}: want 1 to {MAX_TIMEOUT_DIGITS} decimal digits"
            )));
        };
        found = Some(millis);
    }
    Ok(found)
}

/// Whether an `Origin` names the host and port of `Host` (Origin
/// Validation). The scheme is not compared, and a default port is not
/// filled in.
pub(crate) fn is_same_host(origin: &str, host: &str) -> bool {
    let Some((_, rest)) = origin.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    !authority.is_empty() && authority.eq_ignore_ascii_case(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &WireError) -> ErrorCode {
        err.error.code
    }

    fn message(err: &WireError) -> &str {
        err.error.message.as_deref().unwrap_or_default()
    }

    #[test]
    fn classify_reads_each_client_marker() {
        assert_eq!(
            classify(Frame::Text("M[]"), Codec::Proto).unwrap(),
            ClientMessage::Metadata(b"[]")
        );
        assert_eq!(
            classify(Frame::Binary(b"B\x0a\x02hi"), Codec::Proto).unwrap(),
            ClientMessage::Body(b"\x0a\x02hi")
        );
        // An empty Protobuf message is an empty payload.
        assert_eq!(
            classify(Frame::Binary(b"B"), Codec::Proto).unwrap(),
            ClientMessage::Body(b"")
        );
        assert_eq!(
            classify(Frame::Text("B{\"text\":\"hi\"}"), Codec::Json).unwrap(),
            ClientMessage::Body(b"{\"text\":\"hi\"}")
        );
        assert_eq!(
            classify(Frame::Text("C"), Codec::Proto).unwrap(),
            ClientMessage::End
        );
    }

    #[test]
    fn classify_rejects_what_a_client_may_not_send() {
        for (frame, want) in [
            (Frame::Text(""), "no marker"),
            (Frame::Binary(b""), "no marker"),
            (Frame::Text("S{}"), "only by a server"),
            (Frame::Text("X"), "unknown marker 0x58"),
            (Frame::Text("M"), "no JSON payload"),
            (Frame::Text("Cx"), "carries a payload"),
        ] {
            let err = classify(frame, Codec::Proto).unwrap_err();
            assert_eq!(code(&err), ErrorCode::Internal);
            assert_eq!(err.close_code, close::PROTOCOL_ERROR);
            assert!(message(&err).contains(want), "{frame:?}: {}", message(&err));
        }
    }

    #[test]
    fn classify_checks_the_frame_type_against_the_codec() {
        // A Protobuf body is binary, a JSON body text, and M and C always text.
        for (frame, codec) in [
            (Frame::Text("B{}"), Codec::Proto),
            (Frame::Binary(b"B{}"), Codec::Json),
            (Frame::Binary(b"M[]"), Codec::Proto),
            (Frame::Binary(b"C"), Codec::Json),
        ] {
            let err = classify(frame, codec).unwrap_err();
            assert!(message(&err).contains("frame"), "{}", message(&err));
        }
    }

    /// A message whose encoding is the bytes it holds.
    #[derive(Clone, Debug, Default, PartialEq)]
    struct Encoded(Vec<u8>);

    impl buffa::DefaultInstance for Encoded {
        fn default_instance() -> &'static Self {
            static EMPTY: Encoded = Encoded(Vec::new());
            &EMPTY
        }
    }

    impl Message for Encoded {
        fn compute_size(&self, _sizes: &mut SizeCache) -> u32 {
            self.0.len() as u32
        }

        fn write_to(&self, _sizes: &mut SizeCache, buf: &mut impl buffa::EncodeSink) {
            buf.put_slice(&self.0);
        }

        fn merge_field(
            &mut self,
            tag: buffa::encoding::Tag,
            buf: &mut impl bytes::Buf,
            _ctx: buffa::DecodeContext<'_>,
        ) -> Result<(), buffa::DecodeError> {
            buffa::encoding::skip_field(tag, buf)
        }

        fn clear(&mut self) {
            self.0.clear();
        }
    }

    #[test]
    fn a_body_is_its_marker_and_the_encoded_response() {
        assert_eq!(
            proto_body(&Encoded(b"\x0a\x02hi".to_vec())).unwrap(),
            b"B\x0a\x02hi"
        );
        // An empty Protobuf message is an empty payload.
        assert_eq!(proto_body(&Encoded::default()).unwrap(), b"B");
        assert_eq!(
            json_body(b"{\"text\":\"hi\"}").unwrap(),
            "B{\"text\":\"hi\"}"
        );
        assert!(json_body(b"\xff").is_err());
    }

    #[test]
    fn end_stream_is_an_empty_object_on_success() {
        assert_eq!(end_stream(None), "S{}");
    }

    #[test]
    fn end_stream_carries_the_error_and_its_trailers() {
        let mut trailers = HeaderMap::new();
        trailers.append("x-reason", HeaderValue::from_static("one"));
        trailers.append("x-reason", HeaderValue::from_static("two"));
        trailers.insert("connect-secret", HeaderValue::from_static("no"));
        let err = ConnectError::invalid_argument("bad name").with_trailers(trailers);
        let end = end_stream(Some(&err));
        let json: serde_json::Value = serde_json::from_str(end.strip_prefix('S').unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "error": { "code": "invalid_argument", "message": "bad name" },
                "metadata": { "x-reason": ["one", "two"] },
            })
        );
    }

    #[test]
    fn metadata_decodes_keys_with_their_values() {
        let entries = decode_metadata(br#"[["x-tenant"," acme\t"],["x-tag","a","b"]]"#).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "x-tenant");
        assert_eq!(entries[0].1, ["acme"]);
        assert_eq!(entries[1].1, ["a", "b"]);
        assert!(decode_metadata(b"[]").unwrap().is_empty());
    }

    #[test]
    fn metadata_rejects_malformed_entries() {
        for (payload, want) in [
            (r#"{"x-a":"b"}"#, "not an array"),
            (r#"[["x-a",1]]"#, "not an array"),
            (r#"[[]]"#, "entry is empty"),
            (r#"[["X-A","b"]]"#, "not lower-case"),
            (r#"[["x a","b"]]"#, "invalid metadata key"),
            (r#"[["x-a","b"],["x-a","c"]]"#, "more than one entry"),
            (r#"[["x-a"]]"#, "has no values"),
            (r#"[["x-a","b\u0000"]]"#, "invalid metadata value"),
            (r#"[["x-a","é"]]"#, "invalid metadata value"),
        ] {
            let err = decode_metadata(payload.as_bytes()).unwrap_err();
            assert_eq!(err.close_code, close::PROTOCOL_ERROR, "{payload}");
            assert!(message(&err).contains(want), "{payload}: {}", message(&err));
        }
    }

    #[test]
    fn metadata_is_bounded() {
        let many = format!("[[\"x-a\"{}]]", ",\"v\"".repeat(MAX_METADATA_VALUES + 1));
        let err = decode_metadata(many.as_bytes()).unwrap_err();
        assert_eq!(code(&err), ErrorCode::ResourceExhausted);
        assert_eq!(err.close_code, close::TOO_LARGE);

        let long = format!("[[\"x-a\",\"{}\"]]", "v".repeat(MAX_METADATA_BYTES));
        let err = decode_metadata(long.as_bytes()).unwrap_err();
        assert_eq!(err.close_code, close::TOO_LARGE);
    }

    #[test]
    fn reserved_keys_cover_fetch_and_the_protocol() {
        for name in [
            "cookie",
            "host",
            "origin",
            "sec-websocket-key",
            "proxy-authorization",
            "connect-timeout-ms",
            "content-type",
        ] {
            assert!(is_reserved_request_key(name), "{name}");
        }
        for name in ["authorization", "x-tenant", "accept-language"] {
            assert!(!is_reserved_request_key(name), "{name}");
        }
    }

    fn offering(protocols: &[&'static str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in protocols {
            headers.append(
                http::header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static(value),
            );
        }
        headers
    }

    #[test]
    fn subprotocol_is_the_first_supported_token() {
        assert_eq!(
            negotiate_subprotocol(&offering(&["chat, connectrpc.1+proto"])),
            Some((Codec::Proto, "connectrpc.1+proto".to_owned()))
        );
        // Repeated headers combine, and unknown codecs are skipped.
        assert_eq!(
            negotiate_subprotocol(&offering(&["connectrpc.1+cbor", "connectrpc.1+proto"])),
            Some((Codec::Proto, "connectrpc.1+proto".to_owned()))
        );
        // Tokens match case-sensitively, and another version is not ours.
        assert_eq!(
            negotiate_subprotocol(&offering(&["connectrpc.1+PROTO"])),
            None
        );
        assert_eq!(
            negotiate_subprotocol(&offering(&["connectrpc.2+proto"])),
            None
        );
        assert_eq!(negotiate_subprotocol(&HeaderMap::new()), None);
    }

    #[test]
    fn json_subprotocol_follows_connectrpcs_json_feature() {
        let json = negotiate_subprotocol(&offering(&["connectrpc.1+json"]));
        match CodecFormat::from_codec("json") {
            Some(_) => assert_eq!(json, Some((Codec::Json, "connectrpc.1+json".to_owned()))),
            None => assert_eq!(json, None),
        }
    }

    #[test]
    fn header_tokens_match_ignoring_case() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::UPGRADE,
            HeaderValue::from_static("h2c, WebSocket"),
        );
        assert!(header_has_token(
            &headers,
            http::header::UPGRADE,
            "websocket"
        ));
        assert!(!header_has_token(&headers, http::header::UPGRADE, "web"));
        assert!(!header_has_token(
            &headers,
            http::header::CONNECTION,
            "upgrade"
        ));
    }

    #[test]
    fn timeout_param_is_one_to_ten_digits() {
        assert_eq!(parse_timeout_param(None).unwrap(), None);
        assert_eq!(parse_timeout_param(Some("a=1&b")).unwrap(), None);
        assert_eq!(
            parse_timeout_param(Some("connect-timeout-ms=0")).unwrap(),
            Some(0)
        );
        assert_eq!(
            parse_timeout_param(Some("a=1&connect-timeout-ms=9999999999")).unwrap(),
            Some(9_999_999_999)
        );
        for query in [
            "connect-timeout-ms",
            "connect-timeout-ms=",
            "connect-timeout-ms=+5",
            "connect-timeout-ms=-5",
            "connect-timeout-ms=1.5",
            "connect-timeout-ms=12345678901",
            "connect-timeout-ms=1&connect-timeout-ms=1",
        ] {
            let err = parse_timeout_param(Some(query)).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{query}");
        }
    }

    #[test]
    fn same_host_compares_the_authority_only() {
        assert!(is_same_host("https://app.test", "app.test"));
        assert!(is_same_host("http://APP.test:8787", "app.test:8787"));
        assert!(is_same_host("https://app.test/path", "app.test"));
        assert!(!is_same_host("https://app.test:8443", "app.test"));
        assert!(!is_same_host("https://evil.test", "app.test"));
        assert!(!is_same_host("null", "app.test"));
        assert!(!is_same_host("https://", ""));
    }
}
