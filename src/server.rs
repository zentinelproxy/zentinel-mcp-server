//! The HTTP side: one MCP endpoint, plus `/healthz`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;

use crate::protocol::{Request, Server};

/// The router for a server whose endpoint is at `path`.
pub fn router(server: Arc<Server>, path: &str, max_request_bytes: usize) -> Router {
    Router::new()
        .route(
            path,
            post(mcp)
                // No server-to-client stream and no sessions to end.
                .get(|| async { method_not_allowed() })
                .delete(|| async { method_not_allowed() }),
        )
        .route("/healthz", get(|| async { "ok\n" }))
        .layer(DefaultBodyLimit::max(max_request_bytes))
        .with_state(server)
}

fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "this server answers POST only\n",
    )
        .into_response()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn mcp(State(server): State<Arc<Server>>, headers: HeaderMap, body: Bytes) -> Response {
    // Streamable HTTP: servers "MUST validate the Origin header on all
    // incoming connections to prevent DNS rebinding attacks". A request that
    // carries one must come from the host it was sent to.
    if let Some(origin) = header_str(&headers, "origin") {
        let host = header_str(&headers, "host").unwrap_or_default();
        let origin_host = origin
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(origin);
        if origin_host != host {
            return (StatusCode::FORBIDDEN, "cross-origin request refused\n").into_response();
        }
    }
    let content_type = header_str(&headers, "content-type").unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
    {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "requests must be application/json\n",
        )
            .into_response();
    }

    let reply = server
        .handle(Request {
            protocol_version: header_str(&headers, "mcp-protocol-version"),
            mcp_method: header_str(&headers, "mcp-method"),
            mcp_name: header_str(&headers, "mcp-name"),
            body: &body,
        })
        .await;
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match reply.body {
        None => status.into_response(),
        Some(doc) => (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_vec(&doc).unwrap_or_default(),
        )
            .into_response(),
    }
}
