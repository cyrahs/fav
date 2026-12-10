//! The API against a real PostgreSQL (`FAV_TEST_DATABASE_URL`), checked against Python.
//!
//! `goldens/api/requests.json` replays requests through the real FastAPI app; each
//! scenario's stored state is seeded into a fresh database here and every exchange must
//! come back the same: status, the headers Python's replay recorded, and the body. The
//! tests after the replay port `tests/test_api_server.py` and
//! `tests/test_credentials_api.py`, and cover what only the Rust side can (the front end
//! files, the archive tables).

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use chrono::{DateTime, TimeZone as _, Utc};
use fav_core::golden;
use fav_core::pyjson::{self, DumpOptions, Value};
use fav_db::SettingsStore;
use fav_db::testdb::TestDatabase;
use fav_runtime::site_sessions::{self, StoredCookie};
use fav_runtime::telegram_bot::BotClient;
use percent_encoding::percent_decode_str;

use crate::router::{self, Request};
use crate::{ApiState, Clock, cors, credentials, openapi};

pub(crate) const TOKEN: &str = "token-for-tests";
const CLIENT_TOKEN: &str = "rsshub-token";

pub(crate) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).single().expect("a valid time")
}

fn fixed_clock() -> Clock {
    Arc::new(fixed_now)
}

fn digest(token: &str) -> String {
    credentials::sha256_hex(token)
}

/// The MCP state of a test API: no log files, UTC, the worker in this process.
pub(crate) fn test_mcp_state() -> crate::mcp::McpState {
    crate::mcp::McpState {
        bootstrap_secrets: vec![TOKEN.to_owned()],
        log_dir: PathBuf::from("/nonexistent/fav-test-logs"),
        timezone: chrono_tz::Tz::UTC,
        timezone_name: "UTC".to_owned(),
        started_at: fixed_now(),
        worker: crate::mcp::WorkerProcess::InProcess,
    }
}

/// One answer, as a test sees it.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Answer {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    pub(crate) fn json(&self) -> Value {
        pyjson::loads(std::str::from_utf8(&self.body).expect("UTF-8")).unwrap_or_else(|error| {
            panic!("not JSON ({error:?}): {:?}", String::from_utf8_lossy(&self.body));
        })
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn error_code(&self) -> String {
        golden::string(golden::get(golden::get(&self.json(), "error"), "code"))
    }
}

/// A fresh database and the API state over it.
pub(crate) struct Harness {
    pub(crate) database: TestDatabase,
    pub(crate) state: ApiState,
}

impl Harness {
    pub(crate) async fn new() -> Self {
        let database = TestDatabase::create().await;
        database.db().ensure_schema().await.expect("the schema");
        let db = database.db().clone();
        let settings = Arc::new(SettingsStore::new(db.clone()));
        let state = ApiState {
            token: TOKEN.to_owned(),
            browser_login: Arc::new(crate::default_browser_login(&db, &settings)),
            settings,
            db,
            // Nothing here reaches it unless a test points it at its own fake.
            bot: BotClient::with_base_url("http://127.0.0.1:9").expect("a client"),
            credential_clients: Vec::new(),
            cors: None,
            web_dist: None,
            clock: fixed_clock(),
            mcp: test_mcp_state(),
            kemono_creators: Arc::new(FakeResolver::default()),
            hanime1_series: Arc::new(FakeSeries::default()),
            hanime1_authors: Arc::new(FakeAuthors::default()),
            readiness: crate::hanime1::Readiness::default(),
            nikke: crate::nikke::NikkeLibraries::default(),
            bd2: crate::bd2::Bd2Libraries::default(),
            azurlane: crate::azurlane::AzurLaneLibraries::default(),
            live2d_overrides: crate::live2d_overrides::postgres_store(database.db().clone()),
            azurlane_origin: Arc::new(FakeOriginProbe::default()),
            rednote_proxy: Arc::new(FakeRedNoteProbe::default()),
            zhihu_collections: Arc::new(FakeZhihuCollections::default()),
            photosets: crate::photosets::Photosets::new(None, database.db().clone()),
        };
        Self { database, state }
    }

    pub(crate) async fn finish(self) {
        self.database.drop_database().await;
    }

    pub(crate) async fn execute(&self, sql: &str, binds: &[&str]) {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()));
        for bind in binds {
            query = query.bind(*bind);
        }
        query
            .execute(self.state.db.pool())
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    pub(crate) async fn store_settings(&self, section: &str, value: &Value) {
        let text = pyjson::dumps(value, &DumpOptions::python_default()).expect("dumpable");
        self.execute(
            "INSERT INTO app_settings (section, value) VALUES ($1, $2::jsonb) ON CONFLICT (section) DO UPDATE SET value = EXCLUDED.value;",
            &[section, &text],
        )
        .await;
        self.state.settings.invalidate_cache();
    }

    pub(crate) async fn store_control_request(&self, row: &Value) {
        let text = |key: &str| row.get(key).map(golden::string);
        let id = golden::int(golden::get(row, "id")).to_string();
        let sql = "INSERT INTO control_requests (id, kind, target, status, requested_at, started_at, finished_at, result, error)
                   VALUES ($1::bigint, $2, $3, $4, $5::timestamptz, $6::timestamptz, $7::timestamptz, $8, $9);";
        let mut query = sqlx::query(sql)
            .bind(id)
            .bind(text("kind").unwrap_or_else(|| "trigger_job".to_owned()))
            .bind(text("target"))
            .bind(text("status"))
            .bind(text("requested_at"))
            .bind(text("started_at"))
            .bind(text("finished_at"));
        query = query
            .bind(text("result").unwrap_or_default())
            .bind(text("error").unwrap_or_default());
        query.execute(self.state.db.pool()).await.expect("a control request");
        self.execute(
            "SELECT setval(pg_get_serial_sequence('control_requests', 'id'), (SELECT MAX(id) FROM control_requests));",
            &[],
        )
        .await;
    }

    pub(crate) async fn store_site_session(&self, row: &Value) {
        let cookies: Vec<StoredCookie> = row
            .get("cookies")
            .map(golden::list)
            .unwrap_or_default()
            .iter()
            .map(|cookie| StoredCookie {
                name: golden::string(golden::get(cookie, "name")),
                value: golden::string(golden::get(cookie, "value")),
                domain: golden::string(golden::get(cookie, "domain")),
                path: golden::string(golden::get(cookie, "path")),
                expires: match golden::get(cookie, "expires") {
                    Value::Float(value) => Some(*value),
                    #[allow(clippy::cast_precision_loss)] // Unix seconds, far below 2^53.
                    Value::Int(value) => Some(*value as f64),
                    _ => None,
                },
            })
            .collect();
        let extra = row.get("extra").map_or_else(
            || "{}".to_owned(),
            |extra| pyjson::dumps(extra, &DumpOptions::python_default()).expect("dumpable"),
        );
        let text = |key: &str| row.get(key).map(golden::string);
        sqlx::query(
            "INSERT INTO site_sessions (site, cookies, account, status, message, expires_at, signed_in_at, checked_at, extra)
             VALUES ($1, $2, $3, $4, $5, $6::timestamptz, $7::timestamptz, $8::timestamptz, $9);",
        )
        .bind(text("site"))
        .bind(site_sessions::encode_cookies(&cookies))
        .bind(text("account").unwrap_or_default())
        .bind(text("status").unwrap_or_default())
        .bind(text("message").unwrap_or_default())
        .bind(text("expires_at"))
        .bind(text("signed_in_at"))
        .bind(text("checked_at"))
        .bind(extra)
        .execute(self.state.db.pool())
        .await
        .expect("a site session");
    }

    /// Seed a golden scenario's `setup`.
    pub(crate) async fn seed(&mut self, setup: &Value) {
        if let Some(Value::Dict(sections)) = setup.get("settings") {
            for (section, value) in sections.iter() {
                self.store_settings(&fav_runtime::pystr::str_key(section), value).await;
            }
        }
        for row in setup.get("control_requests").map(golden::list).unwrap_or_default() {
            self.store_control_request(row).await;
        }
        for row in setup.get("site_sessions").map(golden::list).unwrap_or_default() {
            self.store_site_session(row).await;
        }
        if let Some(raw) = setup.get("credential_clients") {
            self.state.credential_clients = credentials::parse_clients(&golden::string(raw)).expect("valid clients");
        }
        if let Some(origins) = setup.get("cors_origins") {
            let origins = golden::list(origins).iter().map(golden::string).collect();
            let credentials = setup.get("cors_allow_credentials").is_some_and(Value::is_truthy);
            self.state.cors = cors::Cors::new(origins, credentials);
        }
    }

    pub(crate) async fn request(&self, method: &str, target: &str, headers: &[(&str, &str)], body: Option<&str>) -> Answer {
        request_state(&self.state, method, target, headers, body).await
    }

    async fn get(&self, target: &str) -> Answer {
        self.request("GET", target, &[("Authorization", &format!("Bearer {TOKEN}"))], None)
            .await
    }

    async fn send_json(&self, method: &str, target: &str, body: &str) -> Answer {
        let authorization = format!("Bearer {TOKEN}");
        self.request(
            method,
            target,
            &[("Authorization", &authorization), ("content-type", "application/json")],
            Some(body),
        )
        .await
    }
}

/// One request through the router, against any state.
pub(crate) async fn request_state(state: &ApiState, method: &str, target: &str, headers: &[(&str, &str)], body: Option<&str>) -> Answer {
    let (path, query_string) = target.split_once('?').unwrap_or((target, ""));
    let mut header_map = HeaderMap::new();
    header_map.insert("host", HeaderValue::from_static("testserver"));
    for (name, value) in headers {
        header_map.append(
            HeaderName::from_bytes(name.to_lowercase().as_bytes()).expect("a header name"),
            HeaderValue::from_bytes(value.as_bytes()).expect("a header value"),
        );
    }
    let request = Request {
        method: method.to_owned(),
        path: percent_decode_str(path).decode_utf8_lossy().into_owned(),
        query: form_urlencoded::parse(query_string.as_bytes()).into_owned().collect(),
        query_string: query_string.to_owned(),
        headers: header_map,
        body: Bytes::from(body.unwrap_or_default().to_owned()),
    };
    let response = router::handle(state, request).await;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("a body");
    Answer { status, headers, body }
}

/// The headers Python's replay records (`_RESPONSE_HEADERS` and every
/// `access-control-*`).
const RECORDED_HEADERS: [&str; 6] = ["content-type", "www-authenticate", "allow", "cache-control", "location", "vary"];

fn without(value: &Value, keys: &[String]) -> Value {
    match value {
        Value::Dict(dict) => {
            let mut dict = dict.clone();
            for key in keys {
                dict.remove(key);
            }
            Value::Dict(dict)
        }
        other => other.clone(),
    }
}

#[tokio::test]
async fn requests_replay_python() {
    let document = golden::load("api/requests.json");
    for case in golden::cases(&document) {
        let name = golden::string(golden::get(case, "name"));
        let mut harness = Harness::new().await;
        harness.seed(golden::get(case, "setup")).await;
        for exchange in golden::list(golden::get(case, "exchanges")) {
            let request = golden::get(exchange, "request");
            let expected = golden::get(exchange, "response");
            let headers: Vec<(String, String)> = golden::get(request, "headers")
                .as_dict()
                .expect("headers")
                .iter()
                .map(|(key, value)| (fav_runtime::pystr::str_key(key), golden::string(value)))
                .collect();
            let header_refs: Vec<(&str, &str)> = headers.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
            let method = golden::string(golden::get(request, "method"));
            let path = golden::string(golden::get(request, "path"));
            let body = request.get("body").map(golden::string);
            let answer = harness.request(&method, &path, &header_refs, body.as_deref()).await;
            let context = format!("[{name}] {method} {path} {headers:?} {body:?}");

            assert_eq!(
                i128::from(answer.status),
                golden::int(golden::get(expected, "status")),
                "{context}: {}",
                answer.text()
            );
            let expected_headers = golden::get(expected, "headers").as_dict().expect("headers");
            let mut names: Vec<String> = RECORDED_HEADERS.iter().map(|name| (*name).to_owned()).collect();
            names.extend(
                answer
                    .headers
                    .keys()
                    .map(ToString::to_string)
                    .filter(|name| name.starts_with("access-control-")),
            );
            names.extend(expected_headers.iter().map(|(key, _)| fav_runtime::pystr::str_key(key)));
            names.sort();
            names.dedup();
            for header in names {
                assert_eq!(
                    answer.header(&header),
                    expected_headers.get(&header).and_then(Value::as_str),
                    "{context}: header {header}"
                );
            }
            match expected.get("json") {
                Some(json) => {
                    let volatile: Vec<String> = expected
                        .get("volatile")
                        .map(golden::list)
                        .unwrap_or_default()
                        .iter()
                        .map(golden::string)
                        .collect();
                    assert_eq!(without(&answer.json(), &volatile), without(json, &volatile), "{context}");
                    if !volatile.is_empty() {
                        // Python's fake store stamps every request with its fixed clock; pin
                        // the row PostgreSQL stamped so later reads compare exactly.
                        let id = golden::int(golden::get(&answer.json(), "id")).to_string();
                        let requested_at = golden::string(golden::get(json, "requested_at"));
                        harness
                            .execute(
                                "UPDATE control_requests SET requested_at = $2::timestamptz WHERE id = $1::bigint;",
                                &[&id, &requested_at],
                            )
                            .await;
                    }
                }
                None => assert_eq!(answer.text(), golden::string(golden::get(expected, "text")), "{context}"),
            }
        }
        harness.finish().await;
    }
}

// ---------- documents ----------

/// Registry completeness (WP18): Python's 44 operations on 36 paths, every one in the OpenAPI
/// document and in the router's dispatch table, none pending, none extra in the document.
#[test]
fn the_contract_has_python_routes() {
    fn operations(document: &serde_json::Value) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for (path, item) in document["paths"].as_object().expect("paths") {
            for method in item.as_object().expect("a path item").keys() {
                if ["get", "put", "post", "delete", "patch", "head", "options"].contains(&method.as_str()) {
                    found.push((method.to_uppercase(), path.clone()));
                }
            }
        }
        found
    }
    let document = golden::load("api/openapi.json");
    let python: serde_json::Value =
        serde_json::from_str(&pyjson::dumps(&golden::cases(&document)[0], &DumpOptions::compact()).expect("dumpable")).expect("JSON");
    let python = operations(&python);
    assert_eq!(python.len(), 44);
    assert!(openapi::PENDING.is_empty(), "{:?}", openapi::PENDING);

    assert_eq!(operations(&openapi::document_json()), python);

    // The dispatch table serves each of them, not only the hand-built document.
    let served = router::served_operations();
    let missing: Vec<_> = python.iter().filter(|operation| !served.contains(operation)).collect();
    assert!(missing.is_empty(), "operations the router does not serve: {missing:?}");
}

#[tokio::test]
async fn openapi_matches_python_for_every_ported_path() {
    let document = golden::load("api/openapi.json");
    let python: serde_json::Value =
        serde_json::from_str(&pyjson::dumps(&golden::cases(&document)[0], &DumpOptions::compact()).expect("dumpable")).expect("JSON");
    let rust = openapi::document_json();

    assert_eq!(rust["openapi"], python["openapi"]);
    assert_eq!(rust["info"], python["info"]);
    let python_paths = python["paths"].as_object().expect("paths");
    let rust_paths = rust["paths"].as_object().expect("paths");
    for (path, item) in python_paths {
        match rust_paths.get(path) {
            Some(ours) => assert_eq!(ours, item, "{path}"),
            None => assert!(
                openapi::PENDING.iter().any(|(pending, _)| pending == path),
                "{path} is neither served nor pending"
            ),
        }
    }
    for path in rust_paths.keys() {
        assert!(python_paths.contains_key(path), "{path} is not in Python's document");
        assert!(
            !openapi::PENDING.iter().any(|(pending, _)| pending == path),
            "{path} is served and pending"
        );
    }
    // Every schema the served paths reach is Python's, and nothing else is listed.
    let mut referenced = std::collections::BTreeSet::new();
    openapi::referenced_schemas(&rust["paths"], &mut referenced);
    let rust_schemas = rust["components"]["schemas"].as_object().expect("schemas");
    loop {
        let before = referenced.len();
        for name in referenced.clone() {
            openapi::referenced_schemas(&rust_schemas[&name], &mut referenced);
        }
        if referenced.len() == before {
            break;
        }
    }
    let names: Vec<&String> = rust_schemas.keys().collect();
    assert_eq!(names, referenced.iter().collect::<Vec<_>>());
    for (name, schema) in rust_schemas {
        assert_eq!(schema, &python["components"]["schemas"][name], "{name}");
    }
    let harness = Harness::new().await;
    let answer = harness.request("GET", "/openapi.json", &[], None).await;
    assert_eq!(answer.status, 200);
    let served: serde_json::Value = serde_json::from_slice(&answer.body).expect("JSON");
    assert_eq!(served, rust);

    // `==` on JSON objects ignores key order; Swagger UI shows paths, operations,
    // properties and responses in document order, so those orders must be Python's.
    let mut python_orders = Vec::new();
    name_orders(&python, "", false, &mut python_orders);
    let python_orders: std::collections::BTreeMap<String, Vec<String>> = python_orders.into_iter().collect();
    let mut served_orders = Vec::new();
    name_orders(&served, "", false, &mut served_orders);
    for (pointer, keys) in served_orders {
        let expected: Vec<String> = python_orders[&pointer].iter().filter(|key| keys.contains(key)).cloned().collect();
        assert_eq!(keys, expected, "key order at {pointer}");
    }
    harness.finish().await;
}

/// The key order of every object whose keys are names rather than JSON Schema keywords
/// (paths, a path's operations, properties, responses, media types, schemas).
fn name_orders(value: &serde_json::Value, pointer: &str, names: bool, out: &mut Vec<(String, Vec<String>)>) {
    match value {
        serde_json::Value::Object(map) => {
            if names {
                out.push((pointer.to_owned(), map.keys().cloned().collect()));
            }
            for (key, item) in map {
                // Under a name map the keys are names, so only a path's operations are
                // another name map; elsewhere these keywords hold one.
                let child_names = if names {
                    pointer == "/paths"
                } else {
                    matches!(key.as_str(), "paths" | "properties" | "responses" | "content" | "schemas")
                };
                name_orders(item, &format!("{pointer}/{key}"), child_names, out);
            }
        }
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                name_orders(item, &format!("{pointer}/{index}"), false, out);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn documentation_pages_are_fastapis() {
    let harness = Harness::new().await;
    let document = golden::load("api/docs.json");
    for case in golden::cases(&document) {
        let path = golden::string(golden::get(case, "path"));
        let answer = harness.request("GET", &path, &[], None).await;
        assert_eq!(i128::from(answer.status), golden::int(golden::get(case, "status")), "{path}");
        assert_eq!(
            answer.header("content-type"),
            Some(golden::string(golden::get(case, "content_type")).as_str())
        );
        assert_eq!(answer.text(), golden::string(golden::get(case, "body")), "{path}");
        assert_eq!(harness.request("HEAD", &path, &[], None).await.status, 200, "{path}");
    }
    harness.finish().await;
}

// ---------- tests/test_api_server.py ----------

// py: tests/test_api_server.py::test_health_endpoint_returns_ok_without_authorization
#[tokio::test]
async fn health_endpoint_returns_ok_without_authorization() {
    let harness = Harness::new().await;
    let answer = harness.request("GET", "/healthz", &[], None).await;
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"status": "ok", "generated_at": "2026-03-02T00:00:00Z"}"#).unwrap()
    );
    harness.finish().await;
}

/// A fake Bot API answering every call with one status and body.
async fn fake_bot_api(status: u16, body: &'static str) -> String {
    let app = axum::Router::new().fallback(move || async move {
        let mut response = axum::response::Response::new(axum::body::Body::from(body));
        *response.status_mut() = axum::http::StatusCode::from_u16(status).expect("a status");
        response
            .headers_mut()
            .insert("content-type", HeaderValue::from_static("application/json"));
        response
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

async fn configured_bot(harness: &mut Harness, status: u16, body: &'static str) {
    let telegram = pyjson::loads(r#"{"enabled": true, "bot_token": "123:abc", "chat_id": "-100"}"#).unwrap();
    harness.store_settings("notifications.telegram", &telegram).await;
    harness.state.bot = BotClient::with_base_url(&fake_bot_api(status, body).await).expect("a client");
}

// py: tests/test_api_server.py::test_telegram_notification_test_endpoint_returns_delivery_result
#[tokio::test]
async fn telegram_notification_test_endpoint_returns_delivery_result() {
    let mut harness = Harness::new().await;
    configured_bot(&mut harness, 200, r#"{"ok": true, "result": {"message_id": 77}}"#).await;
    let answer = harness.send_json("POST", "/api/v2/notifications/telegram/test", "{}").await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    // The real sender reports no warnings for a plain message; Python's test injects one.
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"status": "delivered", "message_id": 77, "warnings": []}"#).unwrap()
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_telegram_notification_test_endpoint_returns_sanitized_delivery_error
#[tokio::test]
async fn telegram_notification_test_endpoint_returns_sanitized_delivery_error() {
    let mut harness = Harness::new().await;
    configured_bot(
        &mut harness,
        401,
        r#"{"ok": false, "error_code": 401, "description": "Unauthorized"}"#,
    )
    .await;
    let answer = harness.send_json("POST", "/api/v2/notifications/telegram/test", "{}").await;
    assert_eq!(answer.status, 502);
    assert_eq!(
        *golden::get(&answer.json(), "error"),
        pyjson::loads(
            r#"{"code": "telegram_delivery_failed", "message": "Telegram Bot API responded with error 401: Unauthorized", "details": null}"#
        )
        .unwrap()
    );
    // The bot token never reaches the answer.
    assert!(!answer.text().contains("123:abc"));
    harness.finish().await;
}

/// A fake TikHub answering the account lookup, refusing any other key than `key`.
async fn fake_tikhub(status: u16, body: &'static str) -> String {
    let app = axum::Router::new().route(
        "/api/v1/tikhub/user/get_user_info",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            let authorized = headers.get("authorization").is_some_and(|value| value == "Bearer key");
            let mut response = axum::response::Response::new(axum::body::Body::from(if authorized { body } else { "{}" }));
            *response.status_mut() = axum::http::StatusCode::from_u16(if authorized { status } else { 401 }).expect("a status");
            response
                .headers_mut()
                .insert("content-type", HeaderValue::from_static("application/json"));
            response
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

async fn tikhub_answer(token: &str, status: u16, body: &'static str) -> Answer {
    let harness = Harness::new().await;
    let api_url = fake_tikhub(status, body).await;
    let section = pyjson::loads(&format!(r#"{{"api_url": "{api_url}", "token": "{token}"}}"#)).unwrap();
    harness.store_settings("services.tikhub", &section).await;
    let answer = harness.send_json("POST", "/api/v2/services/tikhub/test", "{}").await;
    harness.finish().await;
    answer
}

/// `POST /api/v2/services/tikhub/test` (Python has no test of it): the stored key's
/// account, 422 without a key, 502 when TikHub refuses it or answers oddly.
#[tokio::test]
async fn the_tikhub_test_reads_the_stored_keys_account() {
    let body = r#"{"api_key_data": {"api_key_name": "fav"}, "user_data": {"balance": 1.25, "free_credit": "0.5"}}"#;
    let answer = tikhub_answer("key", 200, body).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"key_name": "fav", "balance": 1.25, "free_credit": 0.5}"#).unwrap()
    );

    let error = |answer: &Answer| golden::get(&answer.json(), "error").clone();
    let answer = tikhub_answer("", 200, body).await;
    assert_eq!(answer.status, 422);
    assert_eq!(
        error(&answer),
        pyjson::loads(r#"{"code": "tikhub_not_configured", "message": "Save a TikHub API key first.", "details": null}"#).unwrap()
    );

    let answer = tikhub_answer("other", 200, body).await;
    assert_eq!(answer.status, 502);
    assert_eq!(
        error(&answer),
        pyjson::loads(r#"{"code": "tikhub_key_refused", "message": "TikHub refused the key (HTTP 401).", "details": null}"#).unwrap()
    );

    let answer = tikhub_answer("key", 500, "{}").await;
    assert_eq!(answer.status, 502);
    assert_eq!(
        error(&answer),
        pyjson::loads(r#"{"code": "tikhub_unreachable", "message": "TikHub answered HTTP 500 without account details.", "details": null}"#)
            .unwrap()
    );
    // The key never reaches an answer.
    assert!(!answer.text().contains("Bearer"));
}

// py: tests/test_api_server.py::test_configured_cors_allows_frontend_origin_preflight
#[tokio::test]
async fn configured_cors_allows_frontend_origin_preflight() {
    let mut harness = Harness::new().await;
    harness.state.cors = cors::Cors::new(vec!["https://game-view.s117.me".to_owned()], true);
    let answer = harness
        .request(
            "OPTIONS",
            "/api/v2/jobs",
            &[
                ("Origin", "https://game-view.s117.me"),
                ("Access-Control-Request-Method", "PUT"),
                ("Access-Control-Request-Headers", "Authorization"),
            ],
            None,
        )
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("access-control-allow-origin"), Some("https://game-view.s117.me"));
    assert_eq!(answer.header("access-control-allow-credentials"), Some("true"));
    assert!(
        answer
            .header("access-control-allow-headers")
            .unwrap_or_default()
            .contains("Authorization")
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_jobs_endpoint_requires_authorization_header
#[tokio::test]
async fn jobs_endpoint_requires_authorization_header() {
    let harness = Harness::new().await;
    let answer = harness.request("GET", "/api/v2/jobs", &[], None).await;
    assert_eq!(answer.status, 401);
    assert_eq!(answer.header("www-authenticate"), Some(r#"Bearer realm="fav-api""#));
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"error": {"code": "missing_authorization", "message": "Authorization header is required.", "details": null}}"#)
            .unwrap()
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_jobs_endpoint_rejects_invalid_token
#[tokio::test]
async fn jobs_endpoint_rejects_invalid_token() {
    let harness = Harness::new().await;
    let answer = harness
        .request("GET", "/api/v2/jobs", &[("Authorization", "Bearer wrong-token")], None)
        .await;
    assert_eq!(answer.status, 403);
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"error": {"code": "invalid_token", "message": "Bearer token is invalid.", "details": null}}"#).unwrap()
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_jobs_endpoint_returns_registered_jobs
#[tokio::test]
async fn jobs_endpoint_returns_registered_jobs() {
    let harness = Harness::new().await;
    let bilibili = pyjson::loads(
        r#"{"enabled": true, "cron": "*/30 * * * *", "accounts": [{"name": "main", "favorites": [{"fav_id": 1, "path": "collection/bilibili/a"}]}]}"#,
    )
    .unwrap();
    harness.store_settings("web.bilibili", &bilibili).await;
    harness
        .store_settings("web.telegram", &pyjson::loads(r#"{"enabled": false, "notify": false}"#).unwrap())
        .await;
    let answer = harness.get("/api/v2/jobs").await;
    assert_eq!(answer.status, 200);
    let body = answer.json();
    let items = golden::list(golden::get(&body, "items"));
    // Every job is listed, whether its source is ported yet or not (DIVERGENCES.md D17).
    assert_eq!(items.len(), 15);
    assert_eq!(golden::int(golden::get(&body, "total")), 15);
    assert_eq!(
        items[0],
        pyjson::loads(
            r#"{"key": "bilibili", "name": "Bilibili", "enabled": true, "notify": true, "cron": "*/30 * * * *", "section": "web.bilibili", "missing_fields": []}"#
        )
        .unwrap()
    );
    let telegram = items
        .iter()
        .find(|item| golden::string(golden::get(item, "key")) == "telegram")
        .expect("telegram");
    assert_eq!(golden::get(telegram, "name"), &Value::from("Telegram"));
    assert_eq!(golden::get(telegram, "enabled"), &Value::Bool(false));
    assert_eq!(golden::get(telegram, "notify"), &Value::Bool(false));
    assert_eq!(golden::get(telegram, "cron"), &Value::from("*/30 * * * *"));
    assert_eq!(golden::get(telegram, "section"), &Value::from("web.telegram"));
    harness.finish().await;
}

fn assert_new_request(answer: &Answer, target: &str) {
    assert_eq!(answer.status, 202, "{}", answer.text());
    let body = answer.json();
    assert_eq!(
        without(&body, &["requested_at".to_owned()]),
        pyjson::loads(&format!(
            r#"{{"id": 1, "target": "{target}", "kind": "trigger_job", "status": "pending", "started_at": null, "finished_at": null, "result": "", "error": ""}}"#
        ))
        .unwrap()
    );
    let requested_at = golden::string(golden::get(&body, "requested_at"));
    assert!(requested_at.ends_with('Z') && requested_at.len() == 20, "{requested_at}");
}

// py: tests/test_api_server.py::test_create_job_request_accepts_disabled_target
#[tokio::test]
async fn create_job_request_accepts_disabled_target() {
    let harness = Harness::new().await;
    let answer = harness.send_json("POST", "/api/v2/job-requests", r#"{"target": "telegram"}"#).await;
    assert_new_request(&answer, "telegram");
    harness.finish().await;
}

// py: tests/test_api_server.py::test_create_job_request_accepts_azurlane_target
#[tokio::test]
async fn create_job_request_accepts_azurlane_target() {
    let harness = Harness::new().await;
    let answer = harness.send_json("POST", "/api/v2/job-requests", r#"{"target": "azurlane"}"#).await;
    assert_new_request(&answer, "azurlane");
    harness.finish().await;
}

// py: tests/test_api_server.py::test_create_job_request_rejects_invalid_target_as_validation_error
#[tokio::test]
async fn create_job_request_rejects_invalid_target_as_validation_error() {
    let harness = Harness::new().await;
    let answer = harness
        .send_json("POST", "/api/v2/job-requests", r#"{"target": "not-a-source"}"#)
        .await;
    assert_eq!(answer.status, 422);
    assert_eq!(answer.error_code(), "validation_error");
    harness.finish().await;
}

async fn seed_requests(harness: &Harness, rows: &[(i64, &str, &str)]) {
    for (id, status, kind) in rows {
        let row = pyjson::loads(&format!(
            r#"{{"id": {id}, "kind": "{kind}", "target": "bilibili", "status": "{status}", "requested_at": "2026-03-01T00:00:{:02}+00:00"}}"#,
            id % 60
        ))
        .unwrap();
        harness.store_control_request(&row).await;
    }
}

fn statuses(answer: &Answer) -> Vec<String> {
    golden::list(golden::get(&answer.json(), "items"))
        .iter()
        .map(|item| golden::string(golden::get(item, "status")))
        .collect()
}

// py: tests/test_api_server.py::test_list_job_requests_accepts_repeated_status_params
#[tokio::test]
async fn list_job_requests_accepts_repeated_status_params() {
    let harness = Harness::new().await;
    seed_requests(
        &harness,
        &[
            (1, "failed", "trigger_job"),
            (2, "rejected", "trigger_job"),
            (3, "pending", "trigger_job"),
        ],
    )
    .await;
    let answer = harness.get("/api/v2/job-requests?status=failed&status=rejected&limit=10").await;
    assert_eq!(answer.status, 200);
    assert_eq!(statuses(&answer), ["rejected", "failed"]);
    let answer = harness.get("/api/v2/job-requests?status=failed&limit=10").await;
    assert_eq!(statuses(&answer), ["failed"]);
    harness.finish().await;
}

// py: tests/test_api_server.py::test_list_job_requests_without_status_passes_none
#[tokio::test]
async fn list_job_requests_without_status_passes_none() {
    let harness = Harness::new().await;
    let rows: Vec<(i64, &str, &str)> = (1..=55)
        .map(|id| {
            (
                id,
                ["pending", "failed", "succeeded"][usize::try_from(id % 3).unwrap()],
                "trigger_job",
            )
        })
        .collect();
    seed_requests(&harness, &rows).await;
    let answer = harness.get("/api/v2/job-requests").await;
    assert_eq!(answer.status, 200);
    // No status filter, and the default limit of 50.
    let found = statuses(&answer);
    assert_eq!(found.len(), 50);
    for status in ["pending", "failed", "succeeded"] {
        assert!(found.iter().any(|found| found == status), "{status}");
    }
    harness.finish().await;
}

// py: tests/test_api_server.py::test_list_job_requests_rejects_unknown_status
#[tokio::test]
async fn list_job_requests_rejects_unknown_status() {
    let harness = Harness::new().await;
    let answer = harness.get("/api/v2/job-requests?status=bogus").await;
    assert_eq!(answer.status, 422);
    assert_eq!(answer.error_code(), "validation_error");
    harness.finish().await;
}

// py: tests/test_api_server.py::test_list_job_requests_serializes_scheduled_kind
#[tokio::test]
async fn list_job_requests_serializes_scheduled_kind() {
    let harness = Harness::new().await;
    seed_requests(&harness, &[(1, "succeeded", "scheduled_job")]).await;
    let answer = harness.get("/api/v2/job-requests").await;
    assert_eq!(answer.status, 200);
    let body = answer.json();
    assert_eq!(
        golden::get(&golden::list(golden::get(&body, "items"))[0], "kind"),
        &Value::from("scheduled_job")
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_get_job_request_returns_status_payload
#[tokio::test]
async fn get_job_request_returns_status_payload() {
    let harness = Harness::new().await;
    for (id, status) in [
        (95, "pending"),
        (96, "running"),
        (97, "succeeded"),
        (98, "failed"),
        (99, "rejected"),
    ] {
        seed_requests(&harness, &[(id, status, "trigger_job")]).await;
        let answer = harness.get(&format!("/api/v2/job-requests/{id}")).await;
        assert_eq!(answer.status, 200);
        let body = answer.json();
        assert_eq!(golden::int(golden::get(&body, "id")), i128::from(id));
        assert_eq!(golden::get(&body, "status"), &Value::from(status));
    }
    harness.finish().await;
}

// py: tests/test_api_server.py::test_docs_and_openapi_are_public_and_v2_only
#[tokio::test]
async fn docs_and_openapi_are_public_and_v2_only() {
    let harness = Harness::new().await;
    let docs = harness.request("GET", "/docs", &[], None).await;
    let openapi = harness.request("GET", "/openapi.json", &[], None).await;
    let v1 = harness.request("GET", "/api/v1/health", &[], None).await;

    assert_eq!(docs.status, 200);
    assert_eq!(openapi.status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&openapi.body).expect("JSON");
    let paths = payload["paths"].as_object().expect("paths");
    let methods = |path: &str| -> Vec<String> {
        let mut methods: Vec<String> = paths[path].as_object().expect("operations").keys().cloned().collect();
        methods.sort();
        methods
    };
    let responses = |path: &str| payload["paths"][path]["get"]["responses"].as_object().expect("responses").clone();
    for path in [
        "/api/v2/azurlane/characters",
        "/api/v2/azurlane/sidebar/characters",
        "/api/v2/azurlane/characters/{character_key}",
        "/api/v2/bd2/characters",
        "/api/v2/bd2/characters/{content_id}",
        "/api/v2/jobs",
        "/api/v2/hanime1/videos",
        "/api/v2/hanime1/seeds",
        "/api/v2/settings",
        "/api/v2/archive/sources",
        "/api/v2/archive/items",
        "/readyz",
    ] {
        assert!(paths.contains_key(path), "{path}");
    }
    for path in [
        "/api/v2/azurlane/assets/{character_key}/{asset_path}",
        "/api/v2/azurlane/characters/{character_key}/live2d-models/{model_id}/view-overrides/{profile}",
        "/api/v2/bd2/assets/{content_id}/{asset_path}",
        "/api/v2/nikke/assets/{content_id}/{asset_path}",
        "/api/v2/hanime1/seeds/{video_id}",
        "/api/v2/notifications",
        "/api/v2/notifications/ack",
        "/api/v1/health",
    ] {
        assert!(!paths.contains_key(path), "{path}");
    }
    for sidebar in [
        "/api/v2/azurlane/sidebar/characters",
        "/api/v2/bd2/sidebar/characters",
        "/api/v2/nikke/sidebar/characters",
    ] {
        assert!(responses(sidebar).contains_key("304"), "{sidebar}");
    }
    for source in ["bd2", "nikke"] {
        let path = format!("/api/v2/{source}/characters/{{content_id}}/live2d-models/{{model_id}}/view-overrides/{{profile}}");
        assert_eq!(methods(&path), ["delete", "get", "put"]);
    }
    assert_eq!(methods("/api/v2/hanime1/seeds"), ["get", "post"]);
    assert_eq!(methods("/api/v2/hanime1/seeds/{canonical_video_id}"), ["delete"]);
    assert_eq!(methods("/api/v2/hanime1/authors"), ["get", "post"]);
    assert_eq!(methods("/api/v2/hanime1/authors/{author_id}"), ["delete"]);
    assert_eq!(methods("/api/v2/settings/{section}"), ["get", "put"]);
    assert_eq!(methods("/api/v2/notifications/telegram/test"), ["post"]);
    assert_eq!(payload["paths"]["/api/v2/jobs"]["get"]["operationId"], "listJobs");
    assert_eq!(v1.status, 404);
    assert_eq!(
        v1.json(),
        pyjson::loads(r#"{"error": {"code": "not_found", "message": "Not Found", "details": null}}"#).expect("JSON")
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_notifications_endpoints_are_removed
#[tokio::test]
async fn notifications_endpoints_are_removed() {
    let harness = Harness::new().await;
    assert_eq!(harness.get("/api/v2/notifications").await.status, 404);
    assert_eq!(
        harness
            .send_json("POST", "/api/v2/notifications/ack", r#"{"ids": [1]}"#)
            .await
            .status,
        404
    );
    harness.finish().await;
}

async fn stored_section(harness: &Harness, section: &str) -> Option<Value> {
    let text: Option<String> = sqlx::query_scalar("SELECT value::text FROM app_settings WHERE section = $1;")
        .bind(section)
        .fetch_optional(harness.state.db.pool())
        .await
        .expect("a query");
    text.map(|text| pyjson::loads(&text).expect("JSON"))
}

// py: tests/test_api_server.py::test_update_settings_section_rejects_enabling_an_incomplete_source
#[tokio::test]
async fn update_settings_section_rejects_enabling_an_incomplete_source() {
    let harness = Harness::new().await;
    // Bilibili needs at least one account before it can run.
    let answer = harness
        .send_json("PUT", "/api/v2/settings/web.bilibili", r#"{"cron": "0 * * * *", "enabled": true}"#)
        .await;
    assert_eq!(answer.status, 422);
    assert_eq!(
        *golden::get(&answer.json(), "error"),
        pyjson::loads(
            r#"{"code": "incomplete_settings", "message": "Cannot enable a source while its configuration is incomplete.", "details": {"missing_fields": ["accounts"]}}"#
        )
        .unwrap()
    );
    // The rejected payload must not have been persisted.
    assert_eq!(stored_section(&harness, "web.bilibili").await, None);
    harness.finish().await;
}

// py: tests/test_api_server.py::test_update_settings_section_allows_an_incomplete_source_while_disabled
#[tokio::test]
async fn update_settings_section_allows_an_incomplete_source_while_disabled() {
    let harness = Harness::new().await;
    let answer = harness
        .send_json("PUT", "/api/v2/settings/web.bilibili", r#"{"cron": "0 * * * *", "enabled": false}"#)
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(
        golden::get(&answer.json(), "missing_fields"),
        &pyjson::loads(r#"["accounts"]"#).unwrap()
    );
    assert!(stored_section(&harness, "web.bilibili").await.is_some());
    harness.finish().await;
}

// py: tests/test_api_server.py::test_update_settings_section_accepts_enabling_a_complete_source
#[tokio::test]
async fn update_settings_section_accepts_enabling_a_complete_source() {
    let harness = Harness::new().await;
    let answer = harness
        .send_json(
            "PUT",
            "/api/v2/settings/web.bilibili",
            r#"{"cron": "0 * * * *", "enabled": true, "accounts": [{"name": "main", "favorites": [{"fav_id": 99, "path": "collection/bilibili/fav"}]}]}"#,
        )
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(golden::get(&answer.json(), "missing_fields"), &Value::List(Vec::new()));
    let stored = stored_section(&harness, "web.bilibili").await.expect("saved");
    assert_eq!(golden::get(&stored, "enabled"), &Value::Bool(true));
    harness.finish().await;
}

// ---------- tests/test_credentials_api.py ----------

async fn credentials_harness() -> Harness {
    let mut harness = Harness::new().await;
    let sessions = pyjson::loads(
        r#"[
            {"site": "bilibili-main", "cookies": [{"name": "SESSDATA", "value": "s", "domain": ".bilibili.com", "path": "/", "expires": 2000000000.0}],
             "account": "某人 (42)", "status": "valid", "signed_in_at": "2026-11-03T00:00:00+00:00", "extra": {"refresh_token": "never-served"}},
            {"site": "rednote", "cookies": [{"name": "web_session", "value": "in-profile", "domain": ".xiaohongshu.com", "path": "/", "expires": null}],
             "account": "某人 (42)", "status": "valid"}
        ]"#,
    )
    .unwrap();
    for row in golden::list(&sessions) {
        harness.store_site_session(row).await;
    }
    harness.state.credential_clients =
        credentials::parse_clients(&format!("rsshub:{}:bilibili-main,rednote,pixiv", digest(CLIENT_TOKEN))).unwrap();
    harness
}

fn client_headers() -> Vec<(&'static str, String)> {
    vec![("Authorization", format!("Bearer {CLIENT_TOKEN}"))]
}

async fn client_get(harness: &Harness, target: &str) -> Answer {
    let headers = client_headers();
    let refs: Vec<(&str, &str)> = headers.iter().map(|(name, value)| (*name, value.as_str())).collect();
    harness.request("GET", target, &refs, None).await
}

// py: tests/test_credentials_api.py::test_a_client_reads_the_cookies_of_its_site
#[tokio::test]
async fn a_client_reads_the_cookies_of_its_site() {
    let harness = credentials_harness().await;
    let answer = client_get(&harness, "/api/v2/credentials/bilibili-main").await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("cache-control"), Some("no-store"));
    let body = answer.json();
    assert_eq!(golden::get(&body, "account"), &Value::from("某人 (42)"));
    assert_eq!(
        *golden::get(&body, "cookies"),
        pyjson::loads(r#"[{"name": "SESSDATA", "value": "s", "domain": ".bilibili.com", "path": "/", "expires": 2000000000.0}]"#).unwrap()
    );
    assert!(!answer.text().contains("never-served"));
    harness.finish().await;
}

// py: tests/test_credentials_api.py::test_the_api_token_is_not_a_credential_client
#[tokio::test]
async fn the_api_token_is_not_a_credential_client() {
    let harness = credentials_harness().await;
    assert_eq!(
        harness.request("GET", "/api/v2/credentials/bilibili-main", &[], None).await.status,
        401
    );
    assert_eq!(
        harness
            .request(
                "GET",
                "/api/v2/credentials/bilibili-main",
                &[("Authorization", "Bearer other")],
                None
            )
            .await
            .status,
        403
    );
    assert_eq!(harness.get("/api/v2/credentials/bilibili-main").await.status, 403);
    harness.finish().await;
}

// py: tests/test_credentials_api.py::test_a_client_is_limited_to_its_sites
#[tokio::test]
async fn a_client_is_limited_to_its_sites() {
    let harness = credentials_harness().await;
    let answer = client_get(&harness, "/api/v2/credentials/twitter").await;
    assert_eq!(answer.status, 403);
    assert_eq!(answer.error_code(), "site_not_allowed");
    harness.finish().await;
}

// py: tests/test_credentials_api.py::test_sessions_without_values_or_rows_are_not_found
#[tokio::test]
async fn sessions_without_values_or_rows_are_not_found() {
    let harness = credentials_harness().await;
    assert_eq!(client_get(&harness, "/api/v2/credentials/rednote").await.status, 404);
    assert_eq!(client_get(&harness, "/api/v2/credentials/pixiv").await.status, 404);
    harness.finish().await;
}

// ---------- the archive tables ----------

/// The golden rows go into the real tables; the API answers Python's serialization of
/// each, newest first, and counts and filters them in PostgreSQL.
#[tokio::test]
async fn archive_lists_the_real_tables() {
    let harness = Harness::new().await;
    let document = golden::load("api/archive.json");
    let mut expected: std::collections::BTreeMap<String, Vec<(String, Value)>> = std::collections::BTreeMap::new();
    for case in &golden::cases(&document)[1..] {
        let Some(source_key) = case.get("source") else { continue };
        let source_key = golden::string(source_key);
        let source = crate::archive::source(&source_key).expect("a source");
        let row = golden::get(case, "row").as_dict().expect("a row");
        let columns: Vec<String> = row
            .iter()
            .map(|(column, _)| format!("\"{}\"", fav_runtime::pystr::str_key(column)))
            .collect();
        let values: Vec<String> = row
            .iter()
            .map(|(_, value)| match value.get("timestamp") {
                Some(timestamp) => format!("'{}'::timestamp", golden::string(timestamp)),
                None => match value {
                    Value::Null => "NULL".to_owned(),
                    Value::Str(text) => format!("'{}'", text.replace('\'', "''")),
                    other => pyjson::dumps(other, &DumpOptions::compact()).expect("a number"),
                },
            })
            .collect();
        let mut extra_columns = String::new();
        let mut extra_values = String::new();
        if source.table == "wechat_inbox" || source.table == "wechat_article" || source.table == "wechat_channel_video" {
            extra_columns.push_str(", talker");
            extra_values.push_str(", ''");
        }
        harness
            .execute(
                &format!(
                    "INSERT INTO {} ({}{extra_columns}) VALUES ({}{extra_values});",
                    source.table,
                    columns.join(", "),
                    values.join(", ")
                ),
                &[],
            )
            .await;
        let created_at = golden::get(golden::get(case, "item"), "created_at");
        expected
            .entry(source_key)
            .or_default()
            .push((created_at.as_str().unwrap_or("").to_owned(), golden::get(case, "item").clone()));
    }

    for (source_key, mut items) in expected {
        // Newest first, missing times last (each source's golden ids already descend with time).
        items.sort_by(|left, right| match (left.0.is_empty(), right.0.is_empty()) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => right.0.cmp(&left.0),
        });
        let answer = harness.get(&format!("/api/v2/archive/items?source={source_key}")).await;
        assert_eq!(answer.status, 200, "{source_key}: {}", answer.text());
        let body = answer.json();
        let got = golden::list(golden::get(&body, "items")).to_vec();
        let want: Vec<Value> = items.into_iter().map(|(_, item)| item).collect();
        assert_eq!(got, want, "{source_key}");
        assert_eq!(golden::int(golden::get(&body, "total")), i128::try_from(want.len()).unwrap());
        assert_eq!(golden::int(golden::get(&body, "limit")), 50);
        assert_eq!(golden::int(golden::get(&body, "offset")), 0);
    }

    // Search is a case-insensitive substring of the search columns; paging is bounded.
    let answer = harness.get("/api/v2/archive/items?source=bilibili&q=%E6%A0%87").await;
    assert_eq!(golden::int(golden::get(&answer.json(), "total")), 1);
    let answer = harness.get("/api/v2/archive/items?source=bilibili&q=bv2YY").await;
    assert_eq!(golden::int(golden::get(&answer.json(), "total")), 1);
    let answer = harness.get("/api/v2/archive/items?source=bilibili&q=%20%20").await;
    assert_eq!(golden::int(golden::get(&answer.json(), "total")), 2);
    let answer = harness.get("/api/v2/archive/items?source=bilibili&limit=1&offset=1").await;
    let body = answer.json();
    assert_eq!(golden::list(golden::get(&body, "items")).len(), 1);
    assert_eq!(
        golden::get(&golden::list(golden::get(&body, "items"))[0], "id"),
        &Value::from("BV2yy")
    );
    let answer = harness
        .get("/api/v2/archive/items?source=bilibili&offset=99999999999999999999")
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(golden::list(golden::get(&answer.json(), "items")).len(), 0);

    let answer = harness.get("/api/v2/archive/sources").await;
    assert_eq!(answer.status, 200);
    let body = answer.json();
    let bilibili = &golden::list(golden::get(&body, "items"))[0];
    assert_eq!(
        *bilibili,
        pyjson::loads(r#"{"source": "bilibili", "name": "Bilibili", "total": 2, "latest_at": "2026-03-01T12:00:00"}"#).unwrap()
    );
    assert_eq!(golden::int(golden::get(&body, "total")), 13);
    harness.finish().await;
}

// ---------- site sessions ----------

#[tokio::test]
async fn site_sessions_never_show_cookie_values() {
    let harness = credentials_harness().await;
    let answer = harness.get("/api/v2/site-sessions").await;
    assert_eq!(answer.status, 200);
    assert!(!answer.text().contains("\"s\""));
    assert!(!answer.text().contains("never-served"));
    assert_eq!(golden::get(&answer.json(), "login"), &Value::Null);
    harness.finish().await;
}

// ---------- the front end ----------

fn front_end() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a directory");
    std::fs::create_dir_all(dir.path().join("assets")).unwrap();
    std::fs::write(dir.path().join("index.html"), "<!doctype html><title>fav</title>").unwrap();
    std::fs::write(dir.path().join("assets/index-abc.js"), "console.log(1)").unwrap();
    std::fs::write(dir.path().join("favicon.ico"), [0u8, 1, 2]).unwrap();
    std::fs::write(dir.path().join("secret.txt"), "outside assets").unwrap();
    dir
}

#[tokio::test]
async fn the_front_end_is_served_with_its_deep_links() {
    let mut harness = Harness::new().await;
    let dist = front_end();
    harness.state.web_dist = Some(PathBuf::from(dist.path()));

    let index = harness.request("GET", "/", &[], None).await;
    assert_eq!(index.status, 200);
    assert_eq!(index.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(index.text(), "<!doctype html><title>fav</title>");
    // A deep link survives a refresh; HEAD too.
    assert_eq!(harness.request("GET", "/records/bilibili", &[], None).await.text(), index.text());
    assert_eq!(harness.request("HEAD", "/logins", &[], None).await.status, 200);
    // The backend's paths stay JSON errors.
    // `/mcp` itself is the MCP endpoint (its own tests); below it is not.
    for path in ["/api/v2/nope", "/mcp/x", "/readyz/x", "/docs/nope", "/healthz/x"] {
        let answer = harness.request("GET", path, &[], None).await;
        assert_eq!(answer.status, 404, "{path}");
        assert_eq!(answer.error_code(), "not_found", "{path}");
    }
    // Only GET and HEAD get the page.
    assert_eq!(harness.request("POST", "/records", &[], None).await.status, 404);

    let script = harness.request("GET", "/assets/index-abc.js", &[], None).await;
    assert_eq!(script.status, 200);
    assert_eq!(script.header("content-type"), Some("text/javascript; charset=utf-8"));
    assert_eq!(script.text(), "console.log(1)");
    // A missing asset or one outside the directory is the page, as Starlette's 404 is.
    assert_eq!(harness.request("GET", "/assets/missing.js", &[], None).await.text(), index.text());
    assert_eq!(
        harness.request("GET", "/assets/../secret.txt", &[], None).await.text(),
        index.text()
    );
    assert_eq!(
        harness.request("GET", "/assets/%2E%2E/secret.txt", &[], None).await.text(),
        index.text()
    );
    // Dot segments inside the directory are resolved, as `os.path.normpath` does.
    let dotted = harness.request("GET", "/assets/x/../index-abc.js", &[], None).await;
    assert_eq!((dotted.status, dotted.text()), (200, "console.log(1)".to_owned()));
    let posted = harness.request("POST", "/assets/index-abc.js", &[], None).await;
    assert_eq!(posted.status, 405);
    assert_eq!(posted.header("allow"), None);
    // `/assets` itself redirects to the mount.
    let bare = harness.request("GET", "/assets", &[], None).await;
    assert_eq!(bare.status, 307);
    assert_eq!(bare.header("location"), Some("http://testserver/assets/"));

    let icon = harness.request("GET", "/favicon.ico", &[], None).await;
    assert_eq!(icon.status, 200);
    assert_eq!(icon.body.as_ref(), [0u8, 1, 2]);
    let head = harness.request("HEAD", "/favicon.ico", &[], None).await;
    assert_eq!(head.status, 405);
    assert_eq!(head.header("allow"), Some("GET"));
    // An icon the build does not have falls back to the page.
    assert_eq!(harness.request("GET", "/icon.svg", &[], None).await.text(), index.text());
    harness.finish().await;
}

#[tokio::test]
async fn without_a_front_end_unknown_paths_are_json() {
    let harness = Harness::new().await;
    let answer = harness.request("GET", "/records", &[], None).await;
    assert_eq!(answer.status, 404);
    assert_eq!(answer.error_code(), "not_found");
    assert_eq!(harness.request("GET", "/assets/index.js", &[], None).await.status, 404);
    harness.finish().await;
}

#[tokio::test]
async fn non_ascii_tokens_are_refused_not_crashed() {
    let harness = Harness::new().await;
    let answer = harness
        .request("GET", "/api/v2/jobs", &[("Authorization", "Bearer tökén")], None)
        .await;
    assert_eq!(answer.status, 403);
    harness.finish().await;
}

// ---------- shutdown ----------

#[tokio::test]
async fn a_stalled_connection_cannot_hold_the_server_after_a_stop() {
    use tokio::io::AsyncWriteExt as _;

    let Harness { database, state } = Harness::new().await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("a port");
    let address = listener.local_addr().expect("an address");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let grace = std::time::Duration::from_millis(300);
    let server = tokio::spawn(crate::serve_listener(
        listener,
        Arc::new(state),
        async move {
            let _ = stopped.await;
        },
        grace,
    ));

    // A request whose headers never end keeps the connection busy forever.
    let mut client = tokio::net::TcpStream::connect(address).await.expect("connected");
    client.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n").await.expect("written");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let stopped_at = std::time::Instant::now();
    stop.send(()).expect("the server is waiting");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the server stops within its grace period")
        .expect("the task ran");
    assert!(result.is_ok(), "{result:?}");
    assert!(stopped_at.elapsed() >= grace, "it waited for the connection first");
    drop(client);
    database.drop_database().await;
}

// ---------- kemono ----------

/// `_KemonoResolver`: records what it was asked and answers Maplestar, or fails.
#[derive(Default)]
pub(crate) struct FakeResolver {
    pub(crate) error: std::sync::Mutex<Option<fav_sources::kemono_creator::ResolveError>>,
    pub(crate) resolved: std::sync::Mutex<Vec<String>>,
}

impl fav_sources::kemono_creator::ResolveCreator for FakeResolver {
    fn resolve<'a>(
        &'a self,
        raw_creator: &'a str,
    ) -> fav_runtime::BoxFuture<'a, Result<fav_sources::kemono_creator::ResolvedCreator, fav_sources::kemono_creator::ResolveError>> {
        Box::pin(async move {
            self.resolved.lock().expect("lock").push(raw_creator.to_owned());
            if let Some(error) = self.error.lock().expect("lock").clone() {
                return Err(error);
            }
            Ok(fav_sources::kemono_creator::ResolvedCreator {
                service: "fanbox".to_owned(),
                id: "70050825".to_owned(),
                name: "Maplestar".to_owned(),
            })
        })
    }
}

// py: tests/test_api_server.py::test_resolve_kemono_creator_returns_resolved_creator
#[tokio::test]
async fn resolve_kemono_creator_returns_resolved_creator() {
    let mut harness = Harness::new().await;
    let resolver = Arc::new(FakeResolver::default());
    harness.state.kemono_creators = resolver.clone();
    let answer = harness
        .send_json(
            "POST",
            "/api/v2/kemono/creators/resolve",
            r#"{"creator": "https://pawchive.pw/fanbox/user/70050825"}"#,
        )
        .await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(*resolver.resolved.lock().unwrap(), ["https://pawchive.pw/fanbox/user/70050825"]);
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"service": "fanbox", "id": "70050825", "name": "Maplestar"}"#).unwrap()
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_resolve_kemono_creator_maps_errors
#[tokio::test]
async fn resolve_kemono_creator_maps_errors() {
    use fav_sources::kemono_creator::ResolveError;
    let cases = [
        (ResolveError::Invalid, 422, "invalid_creator", "Creator id or URL is invalid."),
        (ResolveError::NotFound, 404, "creator_not_found", "Creator not found upstream."),
        (
            ResolveError::Unreachable,
            502,
            "creator_resolve_failed",
            "Unable to reach the Kemono site.",
        ),
        (
            ResolveError::Other("boom".to_owned()),
            500,
            "internal_server_error",
            "Internal server error.",
        ),
    ];
    for (error, status, code, message) in cases {
        let mut harness = Harness::new().await;
        let resolver = Arc::new(FakeResolver::default());
        *resolver.error.lock().unwrap() = Some(error);
        harness.state.kemono_creators = resolver;
        let answer = harness
            .send_json("POST", "/api/v2/kemono/creators/resolve", r#"{"creator": "70050825"}"#)
            .await;
        assert_eq!(answer.status, status, "{code}");
        let expected = format!(r#"{{"error": {{"code": "{code}", "message": "{message}", "details": null}}}}"#);
        assert_eq!(answer.json(), pyjson::loads(&expected).unwrap());
        harness.finish().await;
    }
}

// ---------- hanime1 ----------

/// `_RuntimeService`: seeds in memory, scripted readiness targets and probe outcomes.
#[derive(Default)]
pub(crate) struct FakeSeries {
    pub(crate) seeds: std::sync::Mutex<Vec<fav_sources::runtime_config::RuntimeSeriesSeed>>,
    pub(crate) add_error: std::sync::Mutex<Option<fav_sources::hanime1_series::ServiceError>>,
    pub(crate) added: std::sync::Mutex<Vec<String>>,
    pub(crate) deleted: std::sync::Mutex<Vec<String>>,
    pub(crate) readiness_ids: std::sync::Mutex<Vec<String>>,
    pub(crate) readiness_delay: std::sync::Mutex<std::time::Duration>,
    pub(crate) readiness_calls: std::sync::Mutex<usize>,
    pub(crate) probe_errors: std::sync::Mutex<std::collections::HashMap<String, fav_sources::hanime1_series::ProbeError>>,
    pub(crate) probe_delays: std::sync::Mutex<std::collections::HashMap<String, std::time::Duration>>,
    pub(crate) probe_calls: std::sync::Mutex<Vec<String>>,
}

impl FakeSeries {
    fn with_seed(video_id: &str, title: &str) -> Self {
        let fake = Self::default();
        fake.seeds.lock().unwrap().push(fav_sources::runtime_config::RuntimeSeriesSeed {
            video_id: video_id.to_owned(),
            title: title.to_owned(),
        });
        fake
    }

    fn set_readiness_ids(&self, ids: &[&str]) {
        *self.readiness_ids.lock().unwrap() = ids.iter().map(|id| (*id).to_owned()).collect();
    }
}

impl fav_sources::hanime1_series::SeriesSubscriptions for FakeSeries {
    fn add<'a>(
        &'a self,
        raw_seed: &'a str,
    ) -> fav_runtime::BoxFuture<'a, Result<fav_sources::runtime_config::RuntimeSeriesSeed, fav_sources::hanime1_series::ServiceError>> {
        Box::pin(async move {
            self.added.lock().unwrap().push(raw_seed.to_owned());
            if let Some(error) = self.add_error.lock().unwrap().clone() {
                return Err(error);
            }
            let seed = fav_sources::runtime_config::RuntimeSeriesSeed {
                video_id: "12488".to_owned(),
                title: "屈辱".to_owned(),
            };
            self.seeds.lock().unwrap().push(seed.clone());
            Ok(seed)
        })
    }

    fn list(
        &self,
    ) -> fav_runtime::BoxFuture<'_, Result<Vec<fav_sources::hanime1_series::SeedDetail>, fav_sources::hanime1_series::ServiceError>> {
        Box::pin(async move {
            Ok(self
                .seeds
                .lock()
                .unwrap()
                .iter()
                .map(|seed| fav_sources::hanime1_series::SeedDetail {
                    video_id: seed.video_id.clone(),
                    title: seed.title.clone(),
                    label: seed.label().unwrap(),
                    added_from_video_id: seed.video_id.clone(),
                    video_count: 1,
                    created_at: fixed_now(),
                    updated_at: fixed_now(),
                    last_scanned_at: None,
                    last_scan_error: String::new(),
                    watch_url: format!("https://hanime1.me/watch?v={}", seed.video_id),
                })
                .collect())
        })
    }

    fn delete<'a>(
        &'a self,
        canonical_video_id: &'a str,
    ) -> fav_runtime::BoxFuture<'a, Result<bool, fav_sources::hanime1_series::ServiceError>> {
        Box::pin(async move {
            let mut seeds = self.seeds.lock().unwrap();
            let before = seeds.len();
            seeds.retain(|seed| seed.video_id != canonical_video_id);
            self.deleted.lock().unwrap().push(canonical_video_id.to_owned());
            Ok(seeds.len() != before)
        })
    }

    fn readiness_seed_ids(&self, limit: i64) -> fav_runtime::BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async move {
            *self.readiness_calls.lock().unwrap() += 1;
            let delay = *self.readiness_delay.lock().unwrap();
            tokio::time::sleep(delay).await;
            let ids = self.readiness_ids.lock().unwrap();
            Ok(ids.iter().take(usize::try_from(limit).unwrap()).cloned().collect())
        })
    }

    fn probe_seed<'a>(
        &'a self,
        seed_id: &'a str,
        timeout: std::time::Duration,
    ) -> fav_runtime::BoxFuture<'a, Result<(), fav_sources::hanime1_series::ProbeError>> {
        Box::pin(async move {
            assert_eq!(timeout, std::time::Duration::from_secs(10));
            self.probe_calls.lock().unwrap().push(seed_id.to_owned());
            let delay = self.probe_delays.lock().unwrap().get(seed_id).copied().unwrap_or_default();
            tokio::time::sleep(delay).await;
            match self.probe_errors.lock().unwrap().get(seed_id) {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        })
    }
}

/// `_AuthorService`.
#[derive(Default)]
pub(crate) struct FakeAuthors {
    pub(crate) authors: std::sync::Mutex<Vec<fav_sources::hanime1_author::AuthorDetail>>,
    pub(crate) add_error: std::sync::Mutex<Option<fav_sources::hanime1_series::ServiceError>>,
    pub(crate) added: std::sync::Mutex<Vec<String>>,
    pub(crate) deleted: std::sync::Mutex<Vec<String>>,
}

impl fav_sources::hanime1_author::AuthorSubscriptions for FakeAuthors {
    fn add<'a>(
        &'a self,
        raw_author: &'a str,
    ) -> fav_runtime::BoxFuture<'a, Result<fav_sources::hanime1_author::AddedAuthor, fav_sources::hanime1_series::ServiceError>> {
        Box::pin(async move {
            self.added.lock().unwrap().push(raw_author.to_owned());
            if let Some(error) = self.add_error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(fav_sources::hanime1_author::AddedAuthor {
                author_id: "202534".to_owned(),
                name: "Maplestar".to_owned(),
                author_url: "https://hanime1.me/user/202534/uploaded".to_owned(),
            })
        })
    }

    fn list(
        &self,
    ) -> fav_runtime::BoxFuture<'_, Result<Vec<fav_sources::hanime1_author::AuthorDetail>, fav_sources::hanime1_series::ServiceError>> {
        Box::pin(async move { Ok(self.authors.lock().unwrap().clone()) })
    }

    fn delete<'a>(&'a self, author_id: &'a str) -> fav_runtime::BoxFuture<'a, Result<bool, fav_sources::hanime1_series::ServiceError>> {
        Box::pin(async move {
            let mut authors = self.authors.lock().unwrap();
            let before = authors.len();
            authors.retain(|author| author.author_id != author_id);
            self.deleted.lock().unwrap().push(author_id.to_owned());
            Ok(authors.len() != before)
        })
    }
}

fn error_envelope(code: &str, message: &str) -> Value {
    pyjson::loads(&format!(
        r#"{{"error": {{"code": "{code}", "message": "{message}", "details": null}}}}"#
    ))
    .unwrap()
}

/// `_build_service` turns Hanime1 on, which readiness needs.
async fn readiness_harness(series: Arc<FakeSeries>) -> Harness {
    let mut harness = Harness::new().await;
    harness.state.hanime1_series = series;
    harness
        .store_settings("web.hanime1", &pyjson::loads(r#"{"enabled": true}"#).unwrap())
        .await;
    harness
}

fn hanime1_check(answer: &Answer) -> Value {
    golden::get(golden::get(&answer.json(), "checks"), "hanime1").clone()
}

// py: tests/test_api_server.py::test_readiness_endpoint_returns_ok_when_any_hanime1_probe_succeeds
#[tokio::test]
async fn readiness_endpoint_returns_ok_when_any_hanime1_probe_succeeds() {
    use fav_sources::hanime1_series::ProbeError;
    let series = Arc::new(FakeSeries::default());
    series.set_readiness_ids(&["100", "200", "300"]);
    series.probe_errors.lock().unwrap().extend([
        ("100".to_owned(), ProbeError::ParserIncompatible),
        ("200".to_owned(), ProbeError::Other("RuntimeError: upstream failed".to_owned())),
    ]);
    let harness = readiness_harness(series.clone()).await;

    let answer = harness.request("GET", "/readyz", &[], None).await;

    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(golden::string(golden::get(&answer.json(), "status")), "ok");
    assert_eq!(
        hanime1_check(&answer),
        pyjson::loads(r#"{"status": "ok", "code": "ok", "message": "Hanime1 playlist parsing is healthy.", "sampled_targets": 3}"#)
            .unwrap()
    );
    let mut calls = series.probe_calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(calls, ["100", "200", "300"]);
    harness.finish().await;
}

// py: tests/test_api_server.py::test_readiness_endpoint_returns_on_first_success
#[tokio::test]
async fn readiness_endpoint_returns_on_first_success() {
    let series = Arc::new(FakeSeries::default());
    series.set_readiness_ids(&["fast", "slow"]);
    series
        .probe_delays
        .lock()
        .unwrap()
        .insert("slow".to_owned(), std::time::Duration::from_millis(200));
    let mut harness = readiness_harness(series).await;
    harness.state.readiness.total_timeout = std::time::Duration::from_millis(50);

    let answer = harness.request("GET", "/readyz", &[], None).await;

    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(golden::string(golden::get(&answer.json(), "status")), "ok");
    harness.finish().await;
}

// py: tests/test_api_server.py::test_readiness_total_budget_includes_target_loading
#[tokio::test]
async fn readiness_total_budget_includes_target_loading() {
    let series = Arc::new(FakeSeries::default());
    *series.readiness_delay.lock().unwrap() = std::time::Duration::from_millis(50);
    let mut harness = readiness_harness(series).await;
    harness.state.readiness.total_timeout = std::time::Duration::from_millis(10);

    let answer = harness.request("GET", "/readyz", &[], None).await;

    assert_eq!(answer.status, 503);
    let check = hanime1_check(&answer);
    assert_eq!(golden::string(golden::get(&check, "code")), "upstream_timeout");
    assert_eq!(golden::int(golden::get(&check, "sampled_targets")), 0);
    harness.finish().await;
}

// py: tests/test_api_server.py::test_readiness_endpoint_returns_degraded_for_incompatible_parser
#[tokio::test]
async fn readiness_endpoint_returns_degraded_for_incompatible_parser() {
    use fav_sources::hanime1_series::ProbeError;
    let series = Arc::new(FakeSeries::default());
    series.set_readiness_ids(&["100", "200"]);
    series.probe_errors.lock().unwrap().extend([
        ("100".to_owned(), ProbeError::ParserIncompatible),
        ("200".to_owned(), ProbeError::ParserIncompatible),
    ]);
    let harness = readiness_harness(series).await;

    let answer = harness.request("GET", "/readyz", &[], None).await;

    assert_eq!(answer.status, 503);
    assert_eq!(golden::string(golden::get(&answer.json(), "status")), "degraded");
    let check = hanime1_check(&answer);
    assert_eq!(golden::string(golden::get(&check, "code")), "parser_incompatible");
    assert_eq!(golden::int(golden::get(&check, "sampled_targets")), 2);
    harness.finish().await;
}

#[tokio::test]
async fn readiness_classifies_mixed_and_timed_out_probes() {
    use fav_sources::hanime1_series::ProbeError;
    let other = || ProbeError::Other("HTTPStatusError: 503".to_owned());
    for (errors, code) in [
        (vec![ProbeError::Timeout, ProbeError::Timeout], "upstream_timeout"),
        (vec![ProbeError::ParserIncompatible, other()], "probe_failed"),
        (vec![ProbeError::Timeout, other()], "upstream_unavailable"),
    ] {
        let series = Arc::new(FakeSeries::default());
        series.set_readiness_ids(&["1", "2"]);
        series.probe_errors.lock().unwrap().extend(
            errors
                .into_iter()
                .enumerate()
                .map(|(index, error)| ((index + 1).to_string(), error)),
        );
        let harness = readiness_harness(series).await;
        let answer = harness.request("GET", "/readyz", &[], None).await;
        assert_eq!(answer.status, 503, "{code}");
        assert_eq!(golden::string(golden::get(&hanime1_check(&answer), "code")), code);
        harness.finish().await;
    }
}

// py: tests/test_api_server.py::test_readiness_endpoint_skips_when_no_targets_and_caches_for_five_minutes
#[tokio::test]
async fn readiness_endpoint_skips_when_no_targets_and_caches_for_five_minutes() {
    let now = Arc::new(std::sync::Mutex::new(std::time::Duration::ZERO));
    let series = Arc::new(FakeSeries::default());
    let mut harness = readiness_harness(series.clone()).await;
    let clock = Arc::clone(&now);
    harness.state.readiness = crate::hanime1::Readiness::new(Arc::new(move || *clock.lock().unwrap()));

    let first = harness.request("GET", "/readyz", &[], None).await;
    series.set_readiness_ids(&["100"]);
    *now.lock().unwrap() = std::time::Duration::from_secs(299);
    let second = harness.request("GET", "/readyz", &[], None).await;
    *now.lock().unwrap() = std::time::Duration::from_mins(5);
    let third = harness.request("GET", "/readyz", &[], None).await;

    assert_eq!(first.status, 200);
    assert_eq!(golden::string(golden::get(&hanime1_check(&first), "code")), "no_targets");
    assert_eq!(second.json(), first.json());
    assert_eq!(golden::string(golden::get(&hanime1_check(&third), "code")), "ok");
    assert_eq!(*series.readiness_calls.lock().unwrap(), 2);
    assert_eq!(*series.probe_calls.lock().unwrap(), ["100"]);
    harness.finish().await;
}

// py: tests/test_api_server.py::test_readiness_endpoint_skips_when_hanime1_is_disabled
#[tokio::test]
async fn readiness_endpoint_skips_when_hanime1_is_disabled() {
    let series = Arc::new(FakeSeries::default());
    series.set_readiness_ids(&["100"]);
    let mut harness = Harness::new().await;
    harness.state.hanime1_series = series.clone();

    let answer = harness.request("GET", "/readyz", &[], None).await;

    assert_eq!(answer.status, 200);
    assert_eq!(
        hanime1_check(&answer),
        pyjson::loads(r#"{"status": "skipped", "code": "disabled", "message": "Hanime1 is disabled.", "sampled_targets": 0}"#).unwrap()
    );
    assert_eq!(golden::string(golden::get(&answer.json(), "generated_at")), "2026-03-02T00:00:00Z");
    assert!(series.probe_calls.lock().unwrap().is_empty());
    harness.finish().await;
}

#[tokio::test]
async fn readiness_reports_unloadable_targets() {
    struct Broken;
    impl fav_sources::hanime1_series::SeriesSubscriptions for Broken {
        fn add<'a>(
            &'a self,
            _: &'a str,
        ) -> fav_runtime::BoxFuture<'a, Result<fav_sources::runtime_config::RuntimeSeriesSeed, fav_sources::hanime1_series::ServiceError>>
        {
            unreachable!()
        }
        fn list(
            &self,
        ) -> fav_runtime::BoxFuture<'_, Result<Vec<fav_sources::hanime1_series::SeedDetail>, fav_sources::hanime1_series::ServiceError>>
        {
            Box::pin(async { Err(fav_sources::hanime1_series::ServiceError::Other("db down".to_owned())) })
        }
        fn delete<'a>(&'a self, _: &'a str) -> fav_runtime::BoxFuture<'a, Result<bool, fav_sources::hanime1_series::ServiceError>> {
            Box::pin(async { Err(fav_sources::hanime1_series::ServiceError::Other("db down".to_owned())) })
        }
        fn readiness_seed_ids(&self, _: i64) -> fav_runtime::BoxFuture<'_, Result<Vec<String>, String>> {
            Box::pin(async { Err("db down".to_owned()) })
        }
        fn probe_seed<'a>(
            &'a self,
            _: &'a str,
            _: std::time::Duration,
        ) -> fav_runtime::BoxFuture<'a, Result<(), fav_sources::hanime1_series::ProbeError>> {
            unreachable!()
        }
    }
    let mut harness = Harness::new().await;
    harness.state.hanime1_series = Arc::new(Broken);
    harness
        .store_settings("web.hanime1", &pyjson::loads(r#"{"enabled": true}"#).unwrap())
        .await;

    let answer = harness.request("GET", "/readyz", &[], None).await;
    assert_eq!(answer.status, 503);
    assert_eq!(golden::string(golden::get(&hanime1_check(&answer), "code")), "database_unavailable");
    // The seed list and delete answer 500 on the same failure.
    let auth = bearer();
    let list = harness
        .request("GET", "/api/v2/hanime1/seeds", &[("Authorization", &auth)], None)
        .await;
    assert_eq!(list.status, 500);
    let delete = harness
        .request("DELETE", "/api/v2/hanime1/seeds/1", &[("Authorization", &auth)], None)
        .await;
    assert_eq!(delete.status, 500);
    harness.finish().await;
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

// py: tests/test_api_server.py::test_hanime1_seed_list_and_delete_endpoints_are_available
#[tokio::test]
async fn hanime1_seed_list_and_delete_endpoints_are_available() {
    let series = Arc::new(FakeSeries::with_seed("12488", "屈辱"));
    let mut harness = Harness::new().await;
    harness.state.hanime1_series = series.clone();
    let auth = bearer();
    let headers = [("Authorization", auth.as_str())];

    let list = harness.request("GET", "/api/v2/hanime1/seeds", &headers, None).await;
    let delete = harness.request("DELETE", "/api/v2/hanime1/seeds/12488", &headers, None).await;
    let missing = harness.request("DELETE", "/api/v2/hanime1/seeds/99999", &headers, None).await;
    let invalid = harness.request("DELETE", "/api/v2/hanime1/seeds/abc", &headers, None).await;

    assert_eq!(list.status, 200);
    assert_eq!(
        list.json(),
        pyjson::loads(
            r#"{"items": [{"video_id": "12488", "title": "屈辱", "label": "屈辱 {id-12488}", "added_from_video_id": "12488",
                "video_count": 1, "created_at": "2026-03-02T00:00:00Z", "updated_at": "2026-03-02T00:00:00Z",
                "last_scanned_at": null, "last_scan_error": "", "watch_url": "https://hanime1.me/watch?v=12488"}], "total": 1}"#
        )
        .unwrap()
    );
    assert_eq!(delete.status, 204);
    assert!(delete.body.is_empty());
    assert_eq!(*series.deleted.lock().unwrap(), ["12488", "99999"]);
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json(), error_envelope("not_found", "Hanime1 seed not found."));
    assert_eq!(invalid.status, 422);
    assert_eq!(invalid.error_code(), "validation_error");
    harness.finish().await;
}

// py: tests/test_api_server.py::test_list_hanime1_videos_returns_video_objects
#[tokio::test]
async fn list_hanime1_videos_returns_video_objects() {
    let harness = Harness::new().await;
    harness
        .execute(
            "INSERT INTO hanime1 (id, title, uploader, release_date, plot) VALUES
             ('1001', 'Video One', 'Uploader One', '2024-01-01', 'Plot One'),
             ('1002', 'Video Two', NULL, '  ', NULL),
             (' ', 'blank id', NULL, NULL, NULL);",
            &[],
        )
        .await;
    harness
        .store_settings("web.hanime1", &pyjson::loads(r#"{"host": "https://hanime1.me/"}"#).unwrap())
        .await;

    let answer = harness
        .request("GET", "/api/v2/hanime1/videos", &[("Authorization", &bearer())], None)
        .await;

    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        pyjson::loads(
            r#"{"items": [
                {"video_id": "1001", "title": "Video One", "downloaded": true, "uploader": "Uploader One",
                 "release_date": "2024-01-01", "plot": "Plot One", "watch_url": "https://hanime1.me/watch?v=1001"},
                {"video_id": "1002", "title": "Video Two", "downloaded": true, "uploader": null,
                 "release_date": null, "plot": null, "watch_url": "https://hanime1.me/watch?v=1002"}
            ], "total": 2}"#
        )
        .unwrap()
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_add_hanime1_seed_returns_created_seed
#[tokio::test]
async fn add_hanime1_seed_returns_created_seed() {
    let series = Arc::new(FakeSeries::default());
    let mut harness = Harness::new().await;
    harness.state.hanime1_series = series.clone();

    let answer = harness.send_json("POST", "/api/v2/hanime1/seeds", r#"{"seed": "12488"}"#).await;

    assert_eq!(answer.status, 201, "{}", answer.text());
    assert_eq!(*series.added.lock().unwrap(), ["12488"]);
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"video_id": "12488", "title": "屈辱", "label": "屈辱 {id-12488}"}"#).unwrap()
    );
    // An empty seed fails the body model before the service sees it.
    let empty = harness.send_json("POST", "/api/v2/hanime1/seeds", r#"{"seed": ""}"#).await;
    assert_eq!(empty.status, 422);
    assert_eq!(series.added.lock().unwrap().len(), 1);
    harness.finish().await;
}

async fn add_seed_failing_with(error: fav_sources::hanime1_series::ServiceError) -> Answer {
    let series = Arc::new(FakeSeries::default());
    *series.add_error.lock().unwrap() = Some(error);
    let mut harness = Harness::new().await;
    harness.state.hanime1_series = series;
    let answer = harness.send_json("POST", "/api/v2/hanime1/seeds", r#"{"seed": "12488"}"#).await;
    harness.finish().await;
    answer
}

// py: tests/test_api_server.py::test_add_hanime1_seed_rejects_duplicate_seed
#[tokio::test]
async fn add_hanime1_seed_rejects_duplicate_seed() {
    let answer = add_seed_failing_with(fav_sources::hanime1_series::ServiceError::Duplicate).await;
    assert_eq!(answer.status, 409);
    assert_eq!(answer.json(), error_envelope("duplicate_seed", "Hanime1 seed already exists."));
}

// py: tests/test_api_server.py::test_add_hanime1_seed_returns_resolve_error
#[tokio::test]
async fn add_hanime1_seed_returns_resolve_error() {
    let answer = add_seed_failing_with(fav_sources::hanime1_series::ServiceError::ResolveFailed).await;
    assert_eq!(answer.status, 422);
    assert_eq!(
        answer.json(),
        error_envelope("seed_resolve_failed", "Unable to resolve Hanime1 seed.")
    );
}

#[tokio::test]
async fn add_hanime1_seed_maps_invalid_and_internal_errors() {
    let answer = add_seed_failing_with(fav_sources::hanime1_series::ServiceError::Invalid).await;
    assert_eq!(answer.status, 422);
    assert_eq!(answer.json(), error_envelope("invalid_seed", "Seed format is invalid."));
    let answer = add_seed_failing_with(fav_sources::hanime1_series::ServiceError::Other("boom".to_owned())).await;
    assert_eq!(answer.status, 500);
    assert_eq!(answer.json(), error_envelope("internal_server_error", "Internal server error."));
}

// py: tests/test_api_server.py::test_hanime1_author_list_and_delete_endpoints_are_available
#[tokio::test]
async fn hanime1_author_list_and_delete_endpoints_are_available() {
    let authors = Arc::new(FakeAuthors::default());
    authors.authors.lock().unwrap().push(fav_sources::hanime1_author::AuthorDetail {
        author_id: "202534".to_owned(),
        name: "Maplestar".to_owned(),
        video_count: 34,
        created_at: fixed_now(),
        updated_at: fixed_now(),
        last_scanned_at: None,
        last_scan_error: String::new(),
        author_url: "https://hanime1.me/user/202534/uploaded".to_owned(),
    });
    let mut harness = Harness::new().await;
    harness.state.hanime1_authors = authors.clone();
    let auth = bearer();
    let headers = [("Authorization", auth.as_str())];

    let list = harness.request("GET", "/api/v2/hanime1/authors", &headers, None).await;
    let delete = harness.request("DELETE", "/api/v2/hanime1/authors/202534", &headers, None).await;
    let missing = harness.request("DELETE", "/api/v2/hanime1/authors/99999", &headers, None).await;
    let invalid = harness
        .request("DELETE", "/api/v2/hanime1/authors/not-a-number", &headers, None)
        .await;

    assert_eq!(list.status, 200);
    assert_eq!(
        list.json(),
        pyjson::loads(
            r#"{"items": [{"author_id": "202534", "name": "Maplestar", "author_url": "https://hanime1.me/user/202534/uploaded",
                "video_count": 34, "created_at": "2026-03-02T00:00:00Z", "updated_at": "2026-03-02T00:00:00Z",
                "last_scanned_at": null, "last_scan_error": ""}], "total": 1}"#
        )
        .unwrap()
    );
    assert_eq!(delete.status, 204);
    assert_eq!(*authors.deleted.lock().unwrap(), ["202534", "99999"]);
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json(), error_envelope("not_found", "Hanime1 author not found."));
    assert_eq!(invalid.status, 422);
    harness.finish().await;
}

// py: tests/test_api_server.py::test_add_hanime1_author_returns_created_author
#[tokio::test]
async fn add_hanime1_author_returns_created_author() {
    let authors = Arc::new(FakeAuthors::default());
    let mut harness = Harness::new().await;
    harness.state.hanime1_authors = authors.clone();

    let answer = harness
        .send_json(
            "POST",
            "/api/v2/hanime1/authors",
            r#"{"author": "https://hanime1.me/user/202534/uploaded"}"#,
        )
        .await;

    assert_eq!(answer.status, 201, "{}", answer.text());
    assert_eq!(*authors.added.lock().unwrap(), ["https://hanime1.me/user/202534/uploaded"]);
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"author_id": "202534", "name": "Maplestar", "author_url": "https://hanime1.me/user/202534/uploaded"}"#).unwrap()
    );
    harness.finish().await;
}

// py: tests/test_api_server.py::test_add_hanime1_author_maps_errors
#[tokio::test]
async fn add_hanime1_author_maps_errors() {
    use fav_sources::hanime1_series::ServiceError;
    let cases = [
        (ServiceError::Duplicate, 409, "duplicate_author", "Hanime1 author already exists."),
        (
            ServiceError::ResolveFailed,
            422,
            "author_resolve_failed",
            "Unable to resolve Hanime1 author.",
        ),
        (ServiceError::Invalid, 422, "invalid_author", "Author id or URL is invalid."),
        (
            ServiceError::Other("boom".to_owned()),
            500,
            "internal_server_error",
            "Internal server error.",
        ),
    ];
    for (error, status, code, message) in cases {
        let authors = Arc::new(FakeAuthors::default());
        *authors.add_error.lock().unwrap() = Some(error);
        let mut harness = Harness::new().await;
        harness.state.hanime1_authors = authors;
        let answer = harness
            .send_json("POST", "/api/v2/hanime1/authors", r#"{"author": "202534"}"#)
            .await;
        assert_eq!(answer.status, status, "{code}");
        assert_eq!(answer.json(), error_envelope(code, message));
        harness.finish().await;
    }
}

#[tokio::test]
async fn hanime1_routes_need_the_api_token() {
    let harness = Harness::new().await;
    for (method, path) in [
        ("GET", "/api/v2/hanime1/videos"),
        ("GET", "/api/v2/hanime1/seeds"),
        ("POST", "/api/v2/hanime1/seeds"),
        ("DELETE", "/api/v2/hanime1/seeds/1"),
        ("GET", "/api/v2/hanime1/authors"),
        ("POST", "/api/v2/hanime1/authors"),
        ("DELETE", "/api/v2/hanime1/authors/1"),
    ] {
        // The body is read first but validated after the token.
        let answer = harness
            .request(method, path, &[], if method == "POST" { Some("{}") } else { None })
            .await;
        assert_eq!(answer.status, 401, "{method} {path}");
    }
    let wrong = harness.request("PUT", "/api/v2/hanime1/seeds/1", &[], None).await;
    assert_eq!(wrong.status, 405);
    assert_eq!(wrong.header("allow"), Some("DELETE"));
    harness.finish().await;
}

// ---------- rednote ----------

/// Stands in for the RedNote proxy probe: records the drafts it was given and answers with
/// a reachable exit, or with the `ValueError` of a proxy string `urlsplit` cannot read.
#[derive(Default)]
pub(crate) struct FakeRedNoteProbe {
    pub(crate) calls: std::sync::Mutex<Vec<String>>,
    pub(crate) fail: bool,
}

impl fav_sources::rednote::proxy_probe::ProbeRedNoteProxy for FakeRedNoteProbe {
    fn probe<'a>(&'a self, proxy: &'a str) -> fav_runtime::BoxFuture<'a, Result<fav_sources::rednote::proxy_probe::ProxyProbe, String>> {
        Box::pin(async move {
            self.calls.lock().expect("lock").push(proxy.to_owned());
            if self.fail {
                return Err("Port could not be cast to integer value as 'abc'".to_owned());
            }
            Ok(fav_sources::rednote::proxy_probe::ProxyProbe {
                ok: true,
                code: "ok".to_owned(),
                message: String::new(),
                exit_ip: "203.0.113.7".to_owned(),
                direct: false,
            })
        })
    }
}

// py: tests/test_rednote.py::test_the_proxy_test_button_probes_the_draft_as_typed
#[tokio::test]
async fn the_proxy_test_button_probes_the_draft_as_typed() {
    // Proxies reach the UI in plaintext, so the draft is probed verbatim: no resolution
    // against the stored section.
    let mut harness = Harness::new().await;
    harness
        .send_json("PUT", "/api/v2/settings/web.rednote", r#"{"proxy": "http://stored.example:3128"}"#)
        .await;
    let probe = Arc::new(FakeRedNoteProbe::default());
    harness.state.rednote_proxy = probe.clone();

    let answer = harness
        .send_json(
            "POST",
            "/api/v2/rednote/proxy/test",
            r#"{"proxy": "http://user:pw@home.example:3128"}"#,
        )
        .await;
    let defaults = harness.send_json("POST", "/api/v2/rednote/proxy/test", "{}").await;

    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        pyjson::loads(r#"{"ok": true, "code": "ok", "message": "", "exit_ip": "203.0.113.7", "direct": false}"#).unwrap()
    );
    assert_eq!(defaults.status, 200, "{}", defaults.text());
    assert_eq!(
        *probe.calls.lock().unwrap(),
        ["http://user:pw@home.example:3128".to_owned(), String::new()]
    );
    harness.finish().await;
}

#[tokio::test]
async fn the_rednote_proxy_test_validates_its_body_and_reports_an_unreadable_proxy() {
    let mut harness = Harness::new().await;
    let probe = Arc::new(FakeRedNoteProbe {
        fail: true,
        ..FakeRedNoteProbe::default()
    });
    harness.state.rednote_proxy = probe.clone();

    let wrong_type = harness
        .send_json("POST", "/api/v2/rednote/proxy/test", r#"{"proxy": 3128, "extra": 1}"#)
        .await;
    let unauthorised = harness
        .request(
            "POST",
            "/api/v2/rednote/proxy/test",
            &[("content-type", "application/json")],
            Some("{}"),
        )
        .await;
    let broken = harness
        .send_json("POST", "/api/v2/rednote/proxy/test", r#"{"proxy": "http://home.example:abc"}"#)
        .await;

    assert_eq!(wrong_type.status, 422, "{}", wrong_type.text());
    let detail = wrong_type.json();
    let types: Vec<String> = golden::list(golden::get(golden::get(&detail, "error"), "details"))
        .iter()
        .map(|error| golden::string(golden::get(error, "type")))
        .collect();
    assert_eq!(types, ["string_type", "extra_forbidden"]);
    assert_eq!(unauthorised.status, 401);
    assert_eq!(broken.status, 500);
    assert_eq!(probe.calls.lock().unwrap().len(), 1);
    harness.finish().await;
}

// ---------- azurlane ----------

/// Stands in for the l2d.su origin probe: records the drafts it was given and answers
/// with `result`, or fails to build its client.
#[derive(Default)]
pub(crate) struct FakeOriginProbe {
    pub(crate) calls: std::sync::Mutex<Vec<(String, String)>>,
    pub(crate) fail: bool,
}

impl fav_sources::azurlane::l2d_sources::ProbeOrigin for FakeOriginProbe {
    fn probe<'a>(
        &'a self,
        proxy: &'a str,
        connect_host: &'a str,
    ) -> fav_runtime::BoxFuture<'a, Result<fav_sources::azurlane::l2d_sources::L2DSuOriginProbe, String>> {
        Box::pin(async move {
            self.calls.lock().expect("lock").push((proxy.to_owned(), connect_host.to_owned()));
            if self.fail {
                return Err("Invalid proxy URL".to_owned());
            }
            Ok(fav_sources::azurlane::l2d_sources::L2DSuOriginProbe {
                ok: false,
                code: "http_error".to_owned(),
                message: "https://static.l2d.su/al/data/ships-CN.json returned HTTP 403.".to_owned(),
                exit_ip: "203.0.113.7".to_owned(),
            })
        })
    }
}

#[tokio::test]
async fn the_azurlane_proxy_test_probes_the_draft_without_saving_it() {
    let mut harness = Harness::new().await;
    let probe = Arc::new(FakeOriginProbe::default());
    harness.state.azurlane_origin = probe.clone();

    let answer = harness
        .send_json(
            "POST",
            "/api/v2/azurlane/proxy/test",
            r#"{"origin_proxy": "http://user:pass@proxy.example:8080", "origin_connect_host": " static.l2d.su "}"#,
        )
        .await;
    let defaults = harness.send_json("POST", "/api/v2/azurlane/proxy/test", "{}").await;

    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        pyjson::loads(
            r#"{"ok": false, "code": "http_error", "message": "https://static.l2d.su/al/data/ships-CN.json returned HTTP 403.", "exit_ip": "203.0.113.7"}"#
        )
        .unwrap()
    );
    assert_eq!(defaults.status, 200, "{}", defaults.text());
    // The probe strips what it is given itself, as Python's `probe_l2d_su_origin` does.
    assert_eq!(
        *probe.calls.lock().unwrap(),
        [
            ("http://user:pass@proxy.example:8080".to_owned(), " static.l2d.su ".to_owned()),
            (String::new(), String::new()),
        ]
    );
    let stored = harness.get("/api/v2/settings/web.azurlane").await;
    assert_eq!(stored.status, 200, "{}", stored.text());
    assert!(!stored.text().contains("proxy.example"));
    harness.finish().await;
}

#[tokio::test]
async fn the_azurlane_proxy_test_validates_its_body_and_reports_a_broken_client() {
    let mut harness = Harness::new().await;
    let probe = Arc::new(FakeOriginProbe {
        fail: true,
        ..FakeOriginProbe::default()
    });
    harness.state.azurlane_origin = probe.clone();

    let wrong_type = harness
        .send_json("POST", "/api/v2/azurlane/proxy/test", r#"{"origin_proxy": 8080, "extra": 1}"#)
        .await;
    let unauthorised = harness
        .request(
            "POST",
            "/api/v2/azurlane/proxy/test",
            &[("content-type", "application/json")],
            Some("{}"),
        )
        .await;
    let broken = harness
        .send_json("POST", "/api/v2/azurlane/proxy/test", r#"{"origin_proxy": "http://[::1"}"#)
        .await;

    assert_eq!(wrong_type.status, 422, "{}", wrong_type.text());
    let detail = wrong_type.json();
    let types: Vec<String> = golden::list(golden::get(golden::get(&detail, "error"), "details"))
        .iter()
        .map(|error| golden::string(golden::get(error, "type")))
        .collect();
    assert_eq!(types, ["string_type", "extra_forbidden"]);
    assert_eq!(unauthorised.status, 401);
    assert_eq!(broken.status, 500);
    assert_eq!(
        broken.json(),
        pyjson::loads(r#"{"error": {"code": "internal_server_error", "message": "Internal server error.", "details": null}}"#).unwrap()
    );
    assert_eq!(probe.calls.lock().unwrap().len(), 1);
    harness.finish().await;
}

/// The Zhihu collection lists, as scripted.
#[derive(Default)]
pub(crate) struct FakeZhihuCollections {
    pub(crate) error: Option<fav_sources::zhihu_post::ZhihuError>,
}

impl crate::ListZhihuCollections for FakeZhihuCollections {
    fn list(
        &self,
    ) -> fav_runtime::BoxFuture<'_, Result<fav_sources::zhihu_collections::CollectionLists, fav_sources::zhihu_post::ZhihuError>> {
        use fav_core::settings::ZhihuCollectionOwner;
        use fav_sources::zhihu_collections::{CollectionInfo, CollectionLists};
        Box::pin(async move {
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(CollectionLists {
                account: "某人 (some-one)".to_owned(),
                collections: vec![
                    CollectionInfo {
                        id: 11,
                        title: "fav".to_owned(),
                        owner: ZhihuCollectionOwner::Mine,
                        item_count: Some(5),
                        is_public: false,
                        creator: "某人".to_owned(),
                    },
                    CollectionInfo {
                        id: 22,
                        title: "别人的".to_owned(),
                        owner: ZhihuCollectionOwner::Followed,
                        item_count: None,
                        is_public: true,
                        creator: String::new(),
                    },
                ],
            })
        })
    }
}

#[tokio::test]
async fn the_zhihu_collections_are_listed_for_the_settings_page() {
    let mut harness = Harness::new().await;
    let unauthorised = harness.request("GET", "/api/v2/zhihu/collections", &[], None).await;
    assert_eq!(unauthorised.status, 401);

    let authorization = format!("Bearer {TOKEN}");
    let answer = harness
        .request("GET", "/api/v2/zhihu/collections", &[("authorization", &authorization)], None)
        .await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    let body: serde_json::Value = serde_json::from_str(&answer.text()).expect("JSON");
    assert_eq!(
        body,
        serde_json::json!({
            "account": "某人 (some-one)",
            "collections": [
                {"id": 11, "title": "fav", "owner": "mine", "item_count": 5, "is_public": false, "creator": "某人"},
                {"id": 22, "title": "别人的", "owner": "followed", "item_count": null, "is_public": true, "creator": ""},
            ],
        })
    );

    harness.state.zhihu_collections = Arc::new(FakeZhihuCollections {
        error: Some(fav_sources::zhihu_post::ZhihuError::Login("sign in".to_owned())),
    });
    let signed_out = harness
        .request("GET", "/api/v2/zhihu/collections", &[("authorization", &authorization)], None)
        .await;
    assert_eq!(signed_out.status, 409);
    assert!(signed_out.text().contains("zhihu_login"), "{}", signed_out.text());

    harness.state.zhihu_collections = Arc::new(FakeZhihuCollections {
        error: Some(fav_sources::zhihu_post::ZhihuError::Outage("browser down".to_owned())),
    });
    let down = harness
        .request("GET", "/api/v2/zhihu/collections", &[("authorization", &authorization)], None)
        .await;
    assert_eq!(down.status, 502);
    assert!(down.text().contains("zhihu_unavailable"), "{}", down.text());
}

// ---------- the Emby plugin's Huangguo routes (huangguo_media) ----------

async fn huangguo_media_harness() -> Harness {
    let mut harness = Harness::new().await;
    harness
        .execute(
            "INSERT INTO huangguo_series (video_id, category, title, author, tags, dir_name, tier, plot, score, premiered, finished) VALUES \
             (101, '短剧', '巨乳妈妈', '黄果官方', '都市,乱伦', '巨乳妈妈', 'favorite', '她 & 他', 9.5, '2026-11-25 14:59:54', TRUE), \
             (202, '漫剧', '同名', '', '', '同名', 'new', '', NULL, '', FALSE), \
             (203, '短剧', '同名', '', '', '同名', 'new', '', NULL, '', FALSE)",
            &[],
        )
        .await;
    harness
        .execute(
            "INSERT INTO huangguo (video_id, ep_num, title, series_title, category, duration, local_path, tier, size) VALUES \
             (101, 2, '第2集', '巨乳妈妈', '短剧', 480, '', 'favorite', 1), (101, 1, '第1集', '巨乳妈妈', '短剧', 484, '', 'favorite', 1)",
            &[],
        )
        .await;
    harness
        .execute(
            "INSERT INTO huangguo_images (video_id, ep_num, content_type, data) VALUES \
             (101, 0, 'image/png', decode('89504e47', 'hex')), (101, 1, 'image/jpeg', decode('ffd8ffe0', 'hex'))",
            &[],
        )
        .await;
    harness.state.credential_clients = credentials::parse_clients(&format!(
        "emby:{}:huangguo-media rsshub:{}:bilibili-main",
        digest(CLIENT_TOKEN),
        digest("other-client-token")
    ))
    .unwrap();
    harness
}

fn encoded(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[tokio::test]
async fn the_emby_plugin_reads_a_huangguo_series_by_its_folder() {
    let harness = huangguo_media_harness().await;
    let answer = client_get(&harness, &format!("/media/huangguo/series?dir_name={}", encoded("巨乳妈妈"))).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert_eq!(
        answer.json(),
        pyjson::loads(
            r#"{"id": 101, "title": "巨乳妈妈", "category": "短剧", "dir_name": "巨乳妈妈", "plot": "她 & 他", "author": "黄果官方",
                "tags": ["都市", "乱伦"], "score": 9.5, "premiere_date": "2026-11-25", "finished": true,
                "url": "https://huangguoai.com/video/101/", "has_poster": true,
                "poster_url": "/media/huangguo/series/101/poster?sig=6741bff99c87c3ec7674aad855fd3272",
                "episodes": [{"ep_num": 1, "title": "第1集", "duration": 484, "has_thumbnail": true,
                              "thumbnail_url": "/media/huangguo/series/101/episodes/1/thumbnail?sig=a55784c2653c041cb002b1564925fdaa"},
                             {"ep_num": 2, "title": "第2集", "duration": 480, "has_thumbnail": false, "thumbnail_url": null}]}"#
        )
        .unwrap()
    );
    assert_eq!(client_get(&harness, "/media/huangguo/series/101").await.json(), answer.json());

    // A name two categories share needs its category folder.
    let shared = format!("/media/huangguo/series?dir_name={}", encoded("同名"));
    assert_eq!(client_get(&harness, &shared).await.status, 409);
    let manju = client_get(&harness, &format!("{shared}&category={}", encoded("漫剧"))).await;
    assert_eq!(golden::get(&manju.json(), "id"), &Value::from(202));
    assert_eq!(golden::get(&manju.json(), "premiere_date"), &Value::Null);
    assert_eq!(golden::get(&manju.json(), "poster_url"), &Value::Null);
    let missing = client_get(&harness, &format!("/media/huangguo/series?dir_name={}", encoded("没有"))).await;
    assert_eq!(missing.status, 404);
    assert_eq!(client_get(&harness, "/media/huangguo/series/999").await.status, 404);
    harness.finish().await;
}

#[tokio::test]
async fn the_emby_plugin_reads_the_poster_and_the_episode_thumbnails() {
    let harness = huangguo_media_harness().await;
    let poster = client_get(&harness, "/media/huangguo/series/101/poster").await;
    assert_eq!(poster.status, 200);
    assert_eq!(poster.header("content-type"), Some("image/png"));
    assert_eq!(poster.body.as_ref(), b"\x89PNG");
    let thumbnail = client_get(&harness, "/media/huangguo/series/101/episodes/1/thumbnail").await;
    assert_eq!((thumbnail.status, thumbnail.header("content-type")), (200, Some("image/jpeg")));
    assert_eq!(thumbnail.body.as_ref(), b"\xff\xd8\xff\xe0");
    assert_eq!(
        client_get(&harness, "/media/huangguo/series/101/episodes/2/thumbnail").await.status,
        404
    );
    assert_eq!(
        client_get(&harness, "/media/huangguo/series/101/episodes/x/thumbnail").await.status,
        404
    );
    harness.finish().await;
}

#[tokio::test]
async fn emby_reads_a_signed_huangguo_image_url_without_a_token() {
    // Emby fetches a provider's image URL itself, without the plugin's header.
    let harness = huangguo_media_harness().await;
    let series = client_get(&harness, "/media/huangguo/series/101").await.json();
    let Value::Str(poster_url) = golden::get(&series, "poster_url").clone() else {
        panic!("no poster_url in {series:?}");
    };
    let poster = harness.request("GET", &poster_url, &[], None).await;
    assert_eq!(poster.status, 200, "{}", poster.text());
    assert_eq!(poster.body.as_ref(), b"\x89PNG");
    let thumbnail_url = "/media/huangguo/series/101/episodes/1/thumbnail?sig=a55784c2653c041cb002b1564925fdaa";
    let thumbnail = harness.request("GET", thumbnail_url, &[], None).await;
    assert_eq!((thumbnail.status, thumbnail.body.as_ref()), (200, &b"\xff\xd8\xff\xe0"[..]));

    // A signature opens only the image it was made for.
    let signature = poster_url.split_once("?sig=").unwrap().1;
    for target in [
        format!("/media/huangguo/series/101/episodes/1/thumbnail?sig={signature}"),
        format!("/media/huangguo/series/202/poster?sig={signature}"),
        "/media/huangguo/series/101/poster?sig=00000000000000000000000000000000".to_owned(),
        "/media/huangguo/series/101/poster?sig=6741bff99c87c3ec".to_owned(),
        "/media/huangguo/series/101/poster?sig=not-hex".to_owned(),
    ] {
        let answer = harness.request("GET", &target, &[], None).await;
        assert_eq!(answer.status, 403, "{target}");
        assert!(answer.text().contains("invalid_signature"), "{target}: {}", answer.text());
    }
    // The series details still need the client's token.
    let details = harness
        .request("GET", &format!("/media/huangguo/series/101?sig={signature}"), &[], None)
        .await;
    assert_eq!(details.status, 401);
    harness.finish().await;
}

#[tokio::test]
async fn only_a_client_with_the_huangguo_media_scope_reads_it() {
    let harness = huangguo_media_harness().await;
    let target = "/media/huangguo/series/101";
    assert_eq!(harness.request("GET", target, &[], None).await.status, 401);
    // Neither the API token nor a client of other sites.
    assert_eq!(harness.get(target).await.status, 403);
    let other = harness
        .request("GET", target, &[("Authorization", "Bearer other-client-token")], None)
        .await;
    assert_eq!(other.status, 403);
    // The scope gives no stored login.
    assert_eq!(client_get(&harness, "/api/v2/credentials/huangguo").await.status, 403);
    // Read-only.
    let headers = client_headers();
    let refs: Vec<(&str, &str)> = headers.iter().map(|(name, value)| (*name, value.as_str())).collect();
    assert_eq!(harness.request("DELETE", target, &refs, None).await.status, 405);
    harness.finish().await;
}
