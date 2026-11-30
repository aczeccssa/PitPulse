use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Request, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::app_state::AppState;

use super::{mcp_tools, middleware::require_mcp_token};

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];

pub(crate) fn router(state: AppState, rest: Router) -> Router<AppState> {
    Router::new()
        .route("/mcp", post(post_message))
        .layer(Extension(rest))
        .route_layer(DefaultBodyLimit::max(64 * 1024))
        .route_layer(middleware::from_fn_with_state(state, require_mcp_token))
        .route_layer(middleware::from_fn(reject_browser_origin))
}

async fn reject_browser_origin(request: Request, next: Next) -> Response {
    // Only native and server-to-server clients are allowed, including when
    // authentication is disabled for local development.
    if request.headers().contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

async fn post_message(
    Extension(rest): Extension<Router>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if headers.get_all("mcp-protocol-version").iter().count() > 1
        || headers.get("mcp-protocol-version").is_some_and(|version| {
            !version
                .to_str()
                .is_ok_and(|version| PROTOCOL_VERSIONS.contains(&version))
        })
    {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let message = match body {
        Ok(Json(value)) => value,
        Err(JsonRejection::JsonSyntaxError(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                rpc_error(Value::Null, -32700, "Parse error"),
            )
                .into_response();
        }
        Err(error) => return error.into_response(),
    };
    let method = message["method"].as_str();
    let id = message.get("id");
    let valid_id = id.is_none_or(|id| id.is_string() || id.is_i64() || id.is_u64());
    if message["jsonrpc"] != "2.0" || method.is_none() || !valid_id {
        return (
            StatusCode::BAD_REQUEST,
            rpc_error(Value::Null, -32600, "Invalid request"),
        )
            .into_response();
    }

    let Some(id) = id else {
        // The server never sends requests or creates sessions. In particular,
        // notifications/initialized is acknowledged without a JSON-RPC body.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params");
    if params.is_some_and(|params| !params.is_object()) {
        return rpc_error(id.clone(), -32602, "Invalid params").into_response();
    }
    let result = match method {
        Some("initialize") => {
            let Some(version) = params.and_then(|p| p["protocolVersion"].as_str()) else {
                return rpc_error(id.clone(), -32602, "protocolVersion is required")
                    .into_response();
            };
            let version = if PROTOCOL_VERSIONS.contains(&version) {
                version
            } else {
                PROTOCOL_VERSIONS[0]
            };
            json!({
                "protocolVersion": version,
                "serverInfo": {"name": "pitpulse", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"tools": {}}
            })
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools": mcp_tools::list()}),
        Some("tools/call") => match mcp_tools::call(rest, &headers, params).await {
            Ok(result) => result,
            Err(message) => return rpc_error(id.clone(), -32602, message).into_response(),
        },
        _ => return rpc_error(id.clone(), -32601, "Method not found").into_response(),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn rpc_error(id: Value, code: i32, message: &str) -> Json<Value> {
    Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
}
