//! MCP catalog and adapters for the authenticated REST API. Client input can
//! select only a declared operation and its parameters, never a URL or method.
use std::{fmt::Write as _, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, header},
    response::Response,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

const MAX_BODY: usize = 16 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Body,
    Events,
    Write,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Path,
    Query,
    Body,
    Local,
}

#[derive(Clone, Copy)]
enum Kind {
    String,
    Integer,
    Choice(&'static [&'static str]),
    Bounded(u64, u64),
}

#[derive(Clone, Copy)]
struct Param {
    name: &'static str,
    place: Place,
    kind: Kind,
    required: bool,
}

const fn param(name: &'static str, place: Place, kind: Kind, required: bool) -> Param {
    Param {
        name,
        place,
        kind,
        required,
    }
}

const SEASON: Param = param("season", Place::Query, Kind::Integer, true);
const OPTIONAL_SEASON: Param = param("season", Place::Query, Kind::Integer, false);
const SESSION: Param = path("sessionId", Kind::String);
const DRIVER: Param = path("driverId", Kind::String);
const MEETING: Param = path("meetingId", Kind::String);
const SERIES: Param = param("series", Place::Query, Kind::Choice(&["f1", "wec"]), false);

const fn path(name: &'static str, kind: Kind) -> Param {
    param(name, Place::Path, kind, true)
}

struct Operation {
    name: &'static str,
    path: &'static str,
    params: &'static [Param],
    mode: Mode,
}

const fn op(name: &'static str, path: &'static str, params: &'static [Param]) -> Operation {
    Operation {
        name,
        path,
        params,
        mode: Mode::Body,
    }
}

struct Tool {
    name: &'static str,
    description: &'static str,
    ops: &'static [Operation],
}

const fn tool(name: &'static str, description: &'static str, ops: &'static [Operation]) -> Tool {
    Tool {
        name,
        description,
        ops,
    }
}

const TOOLS: &[Tool] = &[
    tool(
        "get_calendar",
        "Schedule: list F1 meetings and sessions. Omit season for the current season.",
        &[op("", "/api/v1/calendar", &[OPTIONAL_SEASON])],
    ),
    tool(
        "get_next_meeting",
        "Schedule: get the next F1 meeting. Omit season for the current season.",
        &[op("", "/api/v1/meetings/next", &[OPTIONAL_SEASON])],
    ),
    tool(
        "get_driver_standings",
        "Standings: get F1 driver points and ranks. Omit season for the current season.",
        &[op("", "/api/v1/standings/drivers", &[OPTIONAL_SEASON])],
    ),
    tool(
        "get_constructor_standings",
        "Standings: get F1 constructor points and ranks. Omit season for the current season.",
        &[op("", "/api/v1/standings/constructors", &[OPTIONAL_SEASON])],
    ),
    tool(
        "get_session_results",
        "Results: get the classification for an F1 session using its calendar sessionId.",
        &[op("", "/api/v1/sessions/{sessionId}/results", &[SESSION])],
    ),
    tool(
        "get_season_results",
        "Results: get the F1 season results overview across meetings and sessions.",
        &[op("", "/api/v1/results/season", &[SEASON])],
    ),
    tool(
        "get_analysis",
        "Analysis: session gives one driver's laps, stints, pit stops and optional lap telemetry. season gives a driver's or constructor's season analysis.",
        &[
            op(
                "session",
                "/api/v1/sessions/{sessionId}/drivers/{driverId}/analysis",
                &[
                    SESSION,
                    DRIVER,
                    param("lap", Place::Query, Kind::Integer, false),
                ],
            ),
            op(
                "season",
                "/api/v1/standings/{kind}/{id}/analysis",
                &[
                    SEASON,
                    path("kind", Kind::Choice(&["drivers", "constructors"])),
                    path("id", Kind::String),
                ],
            ),
        ],
    ),
    tool(
        "get_engineering",
        "Engineering: get the season dashboard summary, supported features, FIA technical updates, power unit elements or destructors standings.",
        &[
            op("home", "/api/v1/home", &[SEASON]),
            op("features", "/api/v1/features", &[SEASON]),
            op("techUpdates", "/api/v1/tech-updates", &[SEASON]),
            op("powerUnit", "/api/v1/pu-elements", &[SEASON]),
            op("destructors", "/api/v1/destructors-championship", &[SEASON]),
        ],
    ),
    tool(
        "get_media",
        "Media: list media seasons, read the native asset manifest, get driver media bindings or fetch the original asset bytes by digest.",
        &[
            op("seasons", "/api/v1/seasons", &[]),
            op("manifest", "/api/v1/media/manifest.json", &[]),
            op(
                "driver",
                "/api/v1/seasons/{season}/drivers/{driver}/media",
                &[path("season", Kind::Integer), path("driver", Kind::String)],
            ),
            op(
                "blob",
                "/api/v1/media/blob/{digest}",
                &[path("digest", Kind::String)],
            ),
        ],
    ),
    tool(
        "get_track",
        "Circuit and weather: get the map configuration or the geometry and weather for a calendar meeting.",
        &[
            op("config", "/api/v1/maps/config", &[]),
            op(
                "geometry",
                "/api/v1/meetings/{meetingId}/geometry",
                &[MEETING],
            ),
            op(
                "weather",
                "/api/v1/meetings/{meetingId}/weather",
                &[MEETING],
            ),
        ],
    ),
    tool(
        "get_radar",
        "Weather radar: list available frames or fetch a radar or coverage tile by frame and coordinates.",
        &[
            op("frames", "/api/v1/weather/radar", &[]),
            op(
                "tile",
                "/api/v1/weather/tiles/{kind}/{frame}/{z}/{x}/{y}",
                &[
                    path("kind", Kind::Choice(&["radar", "coverage"])),
                    path("frame", Kind::Integer),
                    path("z", Kind::Integer),
                    path("x", Kind::Integer),
                    path("y", Kind::Integer),
                ],
            ),
        ],
    ),
    tool(
        "get_live_snapshot",
        "Live timing: get the latest F1 or WEC snapshot. Omit view for full data or select activity for a compact snapshot.",
        &[op(
            "",
            "/api/v1/live/snapshot",
            &[
                SERIES,
                param("view", Place::Query, Kind::Choice(&["activity"]), false),
            ],
        )],
    ),
    tool(
        "get_live_events",
        "Live timing: sample a bounded batch of live SSE events, starting with the current snapshot. Defaults to F1, up to 5 events and a 1-second wait.",
        &[Operation {
            name: "",
            path: "/api/v1/live/stream",
            mode: Mode::Events,
            params: &[
                SERIES,
                param("maxEvents", Place::Local, Kind::Bounded(1, 10), false),
                param("waitMs", Place::Local, Kind::Bounded(1, 10_000), false),
            ],
        }],
    ),
    tool(
        "get_team_radio",
        "Live timing: get original F1 team radio audio for the live session and capture IDs listed in the snapshot.",
        &[op(
            "",
            "/api/v1/live/radio/{session}/{id}",
            &[path("session", Kind::String), path("id", Kind::String)],
        )],
    ),
    tool(
        "get_service_status",
        "Operations: check service health or persistent season-cache diagnostics.",
        &[
            op("health", "/api/v1/health", &[]),
            op("seasonCache", "/api/v1/diagnostics/season-cache", &[]),
        ],
    ),
    tool(
        "refresh_data",
        "Operations: trigger a manual calendar, result or standings refresh for a season. Results requires sessionId. This may contact upstream data providers and update stored data.",
        &[Operation {
            name: "",
            path: "/api/v1/refresh",
            mode: Mode::Write,
            params: &[
                param(
                    "target",
                    Place::Body,
                    Kind::Choice(&["calendar", "results", "standings"]),
                    true,
                ),
                param("season", Place::Body, Kind::Integer, true),
                param("sessionId", Place::Body, Kind::String, false),
            ],
        }],
    ),
    tool(
        "refresh_status",
        "Operations: read the progress and result of a manual refresh job returned by refresh_data.",
        &[op(
            "",
            "/api/v1/refresh/{jobId}",
            &[path("jobId", Kind::String)],
        )],
    ),
];

impl Param {
    fn schema(self) -> Value {
        match self.kind {
            Kind::String => json!({"type":"string", "minLength":1}),
            Kind::Integer => json!({"type":"integer"}),
            Kind::Choice(values) => json!({"type":"string", "enum":values}),
            Kind::Bounded(min, max) => json!({"type":"integer", "minimum":min, "maximum":max}),
        }
    }

    fn validate(self, value: &Value) -> bool {
        match self.kind {
            Kind::String => value.as_str().is_some_and(|value| !value.trim().is_empty()),
            Kind::Choice(_) => value.is_string(), // REST owns domain validation.
            Kind::Integer => value.is_i64() || value.is_u64(),
            Kind::Bounded(min, max) => value
                .as_u64()
                .is_some_and(|value| (min..=max).contains(&value)),
        }
    }
}

impl Operation {
    fn schema(&self) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        if !self.name.is_empty() {
            properties.insert(
                "operation".into(),
                json!({"type":"string", "const":self.name}),
            );
            required.push("operation");
        }
        for param in self.params {
            properties.insert(param.name.into(), param.schema());
            if param.required {
                required.push(param.name);
            }
        }
        json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
    }

    fn request(
        &self,
        args: &Map<String, Value>,
        headers: &HeaderMap,
    ) -> Result<Request<Body>, &'static str> {
        if args.keys().any(|name| {
            (name != "operation" || self.name.is_empty())
                && !self.params.iter().any(|param| param.name == name)
        }) {
            return Err("Unknown tool argument");
        }
        let mut uri = self.path.to_owned();
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        let mut body = Map::new();
        for &param in self.params {
            let Some(value) = args.get(param.name) else {
                if param.required {
                    return Err("Missing required tool argument");
                }
                continue;
            };
            if !param.validate(value) {
                return Err("Invalid tool argument type or bounds");
            }
            let value_text = || {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            };
            match param.place {
                Place::Path => {
                    uri = uri.replace(&format!("{{{}}}", param.name), &path_segment(&value_text()));
                }
                Place::Query => {
                    query.append_pair(param.name, &value_text());
                }
                Place::Body => {
                    body.insert(param.name.into(), value.clone());
                }
                Place::Local => {}
            }
        }
        let query = query.finish();
        if !query.is_empty() {
            uri.push('?');
            uri.push_str(&query);
        }
        let mut request = Request::builder().uri(uri);
        if let Some(value) = headers.get(header::AUTHORIZATION) {
            request = request.header(header::AUTHORIZATION, value);
        }
        let body = if self.mode == Mode::Write {
            request = request
                .method(Method::POST)
                .header(header::CONTENT_TYPE, "application/json");
            Body::from(Value::Object(body).to_string())
        } else {
            Body::empty()
        };
        request.body(body).map_err(|_| "Invalid tool URI")
    }
}

fn path_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("writing to String");
        }
    }
    encoded
}

pub(super) fn list() -> Vec<Value> {
    TOOLS.iter().map(|tool| {
        let mut schema = tool.ops[0].schema();
        if tool.ops.len() > 1 {
            let variants: Vec<_> = tool.ops.iter().map(Operation::schema).collect();
            let names: Vec<_> = tool.ops.iter().map(|op| op.name).collect();
            schema = json!({
                "type":"object", "properties":{"operation":{"type":"string", "enum":names}},
                "required":["operation"], "oneOf":variants,
            });
        }
        let writes = tool.ops.iter().any(|op| op.mode == Mode::Write);
        json!({
            "name": tool.name, "description": tool.description, "inputSchema": schema,
            "annotations": {"readOnlyHint": !writes, "destructiveHint": false, "openWorldHint": writes},
        })
    }).collect()
}

pub(super) async fn call(
    rest: Router,
    headers: &HeaderMap,
    params: Option<&Value>,
) -> Result<Value, &'static str> {
    let params = params.ok_or("Tool name is required")?;
    let name = params["name"].as_str().ok_or("Tool name is required")?;
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or("Unknown tool")?;
    let empty = Map::new();
    let args = match params.get("arguments") {
        Some(value) => value
            .as_object()
            .ok_or("Tool arguments must be an object")?,
        None => &empty,
    };
    let op = if tool.ops.len() == 1 {
        &tool.ops[0]
    } else {
        let name = args
            .get("operation")
            .and_then(Value::as_str)
            .ok_or("Operation is required")?;
        tool.ops
            .iter()
            .find(|op| op.name == name)
            .ok_or("Unknown operation")?
    };
    let response = rest
        .oneshot(op.request(args, headers)?)
        .await
        .expect("Axum router is infallible");
    Ok(
        if op.mode == Mode::Events && response.status().is_success() {
            events(response, args).await
        } else {
            body_result(response).await
        },
    )
}

fn text_result(value: &Value, status: u16, headers: &Map<String, Value>) -> Value {
    json!({
        "isError": status >= 400,
        "content": [{"type":"text", "text":value.to_string()}],
        "_meta": {"pitpulse/rest": {"status":status, "headers":headers}},
    })
}

fn response_headers(headers: &HeaderMap) -> Map<String, Value> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.as_str();
            if name.starts_with("x-pitpulse-")
                || matches!(name, "content-type" | "etag" | "retry-after")
            {
                return Some((name.to_owned(), json!(value.to_str().ok()?)));
            }
            None
        })
        .collect()
}

async fn body_result(response: Response) -> Value {
    let status = response.status().as_u16();
    let headers = response_headers(response.headers());
    let mime = headers
        .get("content-type")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let Ok(body) = to_bytes(response.into_body(), MAX_BODY).await else {
        return text_result(
            &json!({"error":{"code":"mcp_response_limit", "message":"Response cannot be read within the MCP body limit"}}),
            502,
            &headers,
        );
    };
    if mime.starts_with("application/json") {
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            return text_result(&value, status, &headers);
        }
    } else if status < 400 {
        return text_result(
            &json!({"mimeType":mime, "encoding":"base64", "data":STANDARD.encode(body)}),
            status,
            &headers,
        );
    }
    text_result(
        &json!({"body":String::from_utf8_lossy(&body)}),
        status,
        &headers,
    )
}

async fn events(response: Response, args: &Map<String, Value>) -> Value {
    let status = response.status().as_u16();
    let headers = response_headers(response.headers());
    let limit = args.get("maxEvents").and_then(Value::as_u64).unwrap_or(5) as usize;
    let wait_ms = args.get("waitMs").and_then(Value::as_u64).unwrap_or(1_000);
    let until = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    let mut stream = response.into_body().into_data_stream();
    let mut items = Vec::new();
    let mut bytes = 0;
    let end = loop {
        if items.len() == limit {
            break "limit";
        }
        match tokio::time::timeout_at(until, stream.next()).await {
            // In-process Axum SSE emits one complete event per body frame.
            Ok(Some(Ok(frame))) => {
                bytes += frame.len();
                if bytes > MAX_EVENT_BYTES {
                    break "sizeLimit";
                }
                if let Some(item) = sse_event(&frame) {
                    items.push(item);
                }
            }
            Ok(Some(Err(_))) => break "readError",
            Ok(None) => break "closed",
            Err(_) => break "timeout",
        }
    };
    text_result(
        &json!({"events":items, "endReason":end}),
        if end == "readError" { 502 } else { status },
        &headers,
    )
}

fn sse_event(frame: &[u8]) -> Option<Value> {
    let frame = std::str::from_utf8(frame).ok()?;
    let event = frame
        .lines()
        .find_map(|line| line.strip_prefix("event: "))?;
    let data = frame
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect::<Vec<_>>()
        .join("\n");
    Some(json!({"event":event, "data":serde_json::from_str::<Value>(&data).ok()?}))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn catalog_covers_each_versioned_route_and_method_once() {
        let source = include_str!("routes.rs");
        let router = source.split_once("pub fn build_router(").unwrap().1;
        let router = router.split_once(".with_state(state)").unwrap().0;
        let mut catalog = BTreeSet::new();
        let mut names = BTreeSet::new();
        for tool in TOOLS {
            assert!(names.insert(tool.name), "duplicate tool {}", tool.name);
            let mut operations = BTreeSet::new();
            for op in tool.ops {
                assert!(
                    operations.insert(op.name),
                    "duplicate operation {}",
                    op.name
                );
                assert_eq!(op.name.is_empty(), tool.ops.len() == 1);
                let method = if op.mode == Mode::Write {
                    "post"
                } else {
                    "get"
                };
                assert!(catalog.insert((method, op.path)), "duplicate {}", op.path);
                for segment in op
                    .path
                    .split('/')
                    .filter_map(|segment| segment.strip_prefix('{'))
                {
                    let name = segment.strip_suffix('}').unwrap();
                    assert!(op.params.iter().any(|param| param.name == name
                        && param.place == Place::Path
                        && param.required));
                }
            }
        }
        let mut routes = BTreeSet::new();
        for route in router.split(".route(").skip(1) {
            let mut parts = route.trim_start().strip_prefix('"').unwrap().splitn(2, '"');
            let path = parts.next().unwrap();
            let registration = parts.next().unwrap().trim_start_matches(',').trim_start();
            let method = registration.split_once('(').unwrap().0;
            assert!(
                routes.insert((method, path)),
                "duplicate REST {method} {path}"
            );
        }
        assert_eq!(names.len(), 17);
        assert_eq!(routes.len(), 29);
        assert_eq!(routes, catalog);
    }

    #[test]
    fn encodes_each_user_value_as_a_single_path_segment() {
        assert_eq!(
            path_segment("a/../b?#%:獅"),
            "a%2F%2E%2E%2Fb%3F%23%25%3A%E7%8D%85"
        );
    }
}
