use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, Response, StatusCode, header},
};
use pitpulse_server::{
    api::web_auth::{WEB_COOKIE, session_value},
    app_state::AppState,
    config::AppConfig,
    server,
    storage::sqlite::Database,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const TOKEN: &str = "test-api-token";

async fn app(token: Option<&str>) -> (Router, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.database.path = dir.path().join("mcp.sqlite");
    config.security.require_token = token.is_some();
    config.security.token = token.map(str::to_owned);
    let database = Database::open(&config.database.path).await.unwrap();
    database.migrate().await.unwrap();
    (server::router(AppState::new(config, database)), dir)
}

fn mcp(body: Value) -> Request<Body> {
    Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn rpc(method: &str, params: Value) -> Request<Body> {
    mcp(json!({"jsonrpc": "2.0", "id": "request-1", "method": method, "params": params}))
}

fn authorize(request: &mut Request<Body>, token: &str) {
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
}

async fn send(app: &Router, request: Request<Body>) -> Response<Body> {
    app.clone().oneshot(request).await.unwrap()
}

async fn payload(response: Response<Body>) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

#[tokio::test]
async fn mcp_and_rest_share_the_configured_bearer() {
    let (app, _dir) = app(Some(TOKEN)).await;
    for (token, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("wrong"), StatusCode::UNAUTHORIZED),
        (Some(TOKEN), StatusCode::OK),
    ] {
        let mut mcp_request = rpc("tools/list", json!({}));
        let mut rest_request = Request::get("/api/v1/health").body(Body::empty()).unwrap();
        if let Some(token) = token {
            authorize(&mut mcp_request, token);
            authorize(&mut rest_request, token);
        }
        for request in [mcp_request, rest_request] {
            let response = send(&app, request).await;
            assert_eq!(response.status(), expected);
            if expected == StatusCode::UNAUTHORIZED {
                assert_eq!(
                    response.headers()[header::WWW_AUTHENTICATE],
                    "Bearer realm=\"PitPulse\""
                );
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            }
        }
    }
}

#[tokio::test]
async fn mcp_does_not_accept_dashboard_cookies_or_query_tokens() {
    let (app, _dir) = app(Some(TOKEN)).await;
    let cookie = format!("{WEB_COOKIE}={}", session_value(TOKEN));
    let rest = Request::get("/api/v1/health")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, rest).await.status(), StatusCode::OK);
    let mut request = rpc("tools/list", json!({}));
    *request.uri_mut() = format!("/mcp?token={TOKEN}").parse().unwrap();
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    assert_eq!(send(&app, request).await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mcp_negotiates_and_returns_the_same_snapshot_as_rest() {
    let (app, _dir) = app(Some(TOKEN)).await;
    let mut initialize = rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}
        }),
    );
    authorize(&mut initialize, TOKEN);
    let response = send(&app, initialize).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("mcp-session-id"));
    let initialized = payload(response).await;
    assert_eq!(initialized["id"], "request-1");
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["capabilities"]["tools"], json!({}));

    let mut notification = mcp(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    authorize(&mut notification, TOKEN);
    let response = send(&app, notification).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(to_bytes(response.into_body(), 1).await.unwrap().is_empty());

    let mut list = rpc("tools/list", json!({}));
    list.headers_mut()
        .insert("mcp-protocol-version", "2025-06-18".parse().unwrap());
    authorize(&mut list, TOKEN);
    let tools = payload(send(&app, list).await).await["result"]["tools"].clone();
    let tools = tools.as_array().unwrap();
    assert_eq!(tools.len(), 17);
    assert!(
        tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == (tool["name"] != "refresh_data"))
    );
    assert!(tools.iter().any(|tool| tool["name"] == "get_live_snapshot"));

    let mut call = rpc(
        "tools/call",
        json!({"name": "get_live_snapshot", "arguments": {"series": "wec"}}),
    );
    authorize(&mut call, TOKEN);
    let response = send(&app, call).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mcp_data: Value = serde_json::from_str(
        payload(response).await["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let rest = Request::get("/api/v1/live/snapshot?series=wec")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(mcp_data, payload(send(&app, rest).await).await);
}

#[tokio::test]
async fn mcp_local_mode_rejects_origins_and_handles_protocol_errors() {
    let (app, _dir) = app(None).await;
    let mut request = rpc("ping", json!({}));
    request
        .headers_mut()
        .insert(header::ORIGIN, "https://example.invalid".parse().unwrap());
    assert_eq!(send(&app, request).await.status(), StatusCode::FORBIDDEN);
    let mut request = rpc("ping", json!({}));
    request
        .headers_mut()
        .insert("mcp-protocol-version", "unsupported".parse().unwrap());
    assert_eq!(send(&app, request).await.status(), StatusCode::BAD_REQUEST);

    let get = Request::get("/mcp").body(Body::empty()).unwrap();
    assert_eq!(
        send(&app, get).await.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let response = send(&app, rpc("ping", json!({}))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(payload(response).await["result"], json!({}));

    let invalid_arguments = rpc(
        "tools/call",
        json!({"name": "get_calendar", "arguments": {"season": "2026"}}),
    );
    assert_eq!(
        payload(send(&app, invalid_arguments).await).await["error"]["code"],
        -32602
    );
    let positional_arguments = rpc(
        "tools/call",
        json!({"name": "get_calendar", "arguments": [2026]}),
    );
    assert_eq!(
        payload(send(&app, positional_arguments).await).await["error"]["code"],
        -32602
    );
    let unavailable = rpc(
        "tools/call",
        json!({"name": "get_session_results", "arguments": {"sessionId": "missing"}}),
    );
    assert_eq!(
        payload(send(&app, unavailable).await).await["result"]["isError"],
        true
    );
    let unknown_method = rpc("unknown", json!({}));
    assert_eq!(
        payload(send(&app, unknown_method).await).await["error"]["code"],
        -32601
    );
}

async fn call(app: &Router, tool: &str, arguments: Value) -> Value {
    let mut request = rpc("tools/call", json!({"name":tool, "arguments":arguments}));
    authorize(&mut request, TOKEN);
    let response = send(app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    payload(response).await
}

fn rest_text(result: &Value) -> Value {
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn mcp_matches_grouped_rest_bodies_and_errors() {
    let (app, _dir) = app(Some(TOKEN)).await;
    for (tool, args, uri) in [
        (
            "get_engineering",
            json!({"operation":"features", "season":2026}),
            "/api/v1/features?season=2026",
        ),
        (
            "get_engineering",
            json!({"operation":"powerUnit", "season":2024}),
            "/api/v1/pu-elements?season=2024",
        ),
        (
            "get_media",
            json!({"operation":"driver", "season":2026, "driver":"hadjar"}),
            "/api/v1/seasons/2026/drivers/hadjar/media",
        ),
        (
            "get_service_status",
            json!({"operation":"seasonCache"}),
            "/api/v1/diagnostics/season-cache",
        ),
        (
            "get_live_snapshot",
            json!({"series":"other"}),
            "/api/v1/live/snapshot?series=other",
        ),
        (
            "get_session_results",
            json!({"sessionId":"x/../../health?season=2026"}),
            "/api/v1/sessions/x%2F%2E%2E%2F%2E%2E%2Fhealth%3Fseason%3D2026/results",
        ),
    ] {
        let result = call(&app, tool, args).await["result"].clone();
        let mut request = Request::get(uri).body(Body::empty()).unwrap();
        authorize(&mut request, TOKEN);
        let rest = send(&app, request).await;
        assert_eq!(
            result["_meta"]["pitpulse/rest"]["status"],
            rest.status().as_u16(),
            "{uri}"
        );
        assert_eq!(result["isError"], !rest.status().is_success(), "{uri}");
        assert_eq!(rest_text(&result), payload(rest).await, "{uri}");
    }
    let invalid = call(
        &app,
        "get_analysis",
        json!({"operation":"session", "sessionId":"known", "driverId":"hadjar", "season":2026}),
    )
    .await;
    assert_eq!(invalid["error"]["code"], -32602);
}

#[tokio::test]
async fn mcp_preserves_media_bytes_and_content_type() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let (app, _dir) = app(Some(TOKEN)).await;
    let mut request = Request::get("/api/v1/media/manifest.json")
        .body(Body::empty())
        .unwrap();
    authorize(&mut request, TOKEN);
    let response = send(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let manifest: Value = serde_json::from_slice(
        &to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let body = manifest.to_string();
    let digest = body
        .split('"')
        .find(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .expect("manifest has a digest");
    let mut request = Request::get(format!("/api/v1/media/blob/{digest}"))
        .body(Body::empty())
        .unwrap();
    authorize(&mut request, TOKEN);
    let rest = send(&app, request).await;
    assert_eq!(rest.status(), StatusCode::OK);
    let mime = rest.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = to_bytes(rest.into_body(), 16 * 1024 * 1024).await.unwrap();
    let result = call(
        &app,
        "get_media",
        json!({"operation":"blob", "digest":digest}),
    )
    .await;
    let asset = rest_text(&result["result"]);
    assert_eq!(asset["mimeType"], mime);
    assert_eq!(asset["encoding"], "base64");
    assert_eq!(
        STANDARD.decode(asset["data"].as_str().unwrap()).unwrap(),
        bytes
    );
}

#[tokio::test]
async fn mcp_reads_a_bounded_batch_of_real_sse_events() {
    let (app, _dir) = app(Some(TOKEN)).await;
    let result = call(
        &app,
        "get_live_events",
        json!({"series":"wec", "maxEvents":1, "waitMs":100}),
    )
    .await;
    let body = rest_text(&result["result"]);
    let snapshot = call(&app, "get_live_snapshot", json!({"series":"wec"})).await;
    let snapshot = rest_text(&snapshot["result"]);
    assert_eq!(
        body,
        json!({"events":[{"event":"snapshot", "data":snapshot["data"]}], "endReason":"limit"})
    );
    let result = call(&app, "get_live_events", json!({"maxEvents":2, "waitMs":20})).await;
    let body = rest_text(&result["result"]);
    assert_eq!(body["endReason"], "timeout");
    assert_eq!(body["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn mcp_manual_refresh_reaches_the_same_queue() {
    use pitpulse_server::api::refresh::{DataRefreshEvent, RefreshStatus, RefreshTarget};

    let dir = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.database.path = dir.path().join("mcp.sqlite");
    config.security.require_token = true;
    config.security.token = Some(TOKEN.to_owned());
    let db = Database::open(&config.database.path).await.unwrap();
    db.migrate().await.unwrap();
    let state = AppState::new(config, db);
    let queue = state.refresh_queue.clone();
    let refresh = tokio::spawn(async move {
        let job = queue.next().await;
        assert!(job.manual);
        assert_eq!(job.request.target, RefreshTarget::Calendar);
        assert_eq!(job.request.season, 2026);
        let event = DataRefreshEvent {
            target: job.request.target,
            season: job.request.season,
            session_id: None,
            status: RefreshStatus::Completed,
            updated_at: "2026-11-30T00:00:00Z".into(),
            retry_after: None,
        };
        queue.finish(job, event.clone()).await;
        event
    });
    let app = server::router(state);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        call(
            &app,
            "refresh_data",
            json!({"season":2026, "target":"calendar"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        rest_text(&result["result"]),
        serde_json::to_value(refresh.await.unwrap()).unwrap()
    );
    let rejected = call(
        &app,
        "refresh_data",
        json!({"season":2026, "target":"results"}),
    )
    .await;
    assert_eq!(rejected["result"]["_meta"]["pitpulse/rest"]["status"], 400);
}

#[tokio::test]
async fn mcp_refresh_status_reads_a_manual_refresh_job() {
    use pitpulse_server::api::refresh::{
        DataRefreshEvent, RefreshRequest, RefreshStatus, RefreshTarget,
    };

    let dir = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.database.path = dir.path().join("mcp.sqlite");
    config.security.require_token = true;
    config.security.token = Some(TOKEN.to_owned());
    let db = Database::open(&config.database.path).await.unwrap();
    db.migrate().await.unwrap();
    let state = AppState::new(config, db);
    let queue = state.refresh_queue.clone();
    let (job_id, completion) = queue
        .enqueue_manual(RefreshRequest {
            season: 2026,
            target: RefreshTarget::Calendar,
            session_id: None,
        })
        .await
        .unwrap();
    let job = queue.next().await;
    queue
        .finish(
            job,
            DataRefreshEvent {
                target: RefreshTarget::Calendar,
                season: 2026,
                session_id: None,
                status: RefreshStatus::Completed,
                updated_at: "2026-11-30T00:00:00Z".into(),
                retry_after: None,
            },
        )
        .await;
    assert_eq!(completion.await.unwrap().status, RefreshStatus::Completed);
    let app = server::router(state);
    let result = call(&app, "refresh_status", json!({ "jobId": job_id })).await;
    let body = rest_text(&result["result"]);
    assert_eq!(body["jobId"], job_id.as_str());
    assert_eq!(body["status"], "completed");
    assert_eq!(body["updatedAt"], "2026-11-30T00:00:00Z");
    assert_eq!(body["statusUrl"], format!("/api/v1/refresh/{job_id}"));
    let missing = call(&app, "refresh_status", json!({ "jobId": "missing" })).await;
    assert_eq!(missing["result"]["_meta"]["pitpulse/rest"]["status"], 404);
}
