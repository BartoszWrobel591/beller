use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use anyhow::{Context, Error};
use aws_lc_rs::digest::{SHA256, digest};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, ETAG, HOST, HeaderName, IF_NONE_MATCH, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{Next, from_fn, map_response};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::runtime;
use tokio::task::spawn_blocking;

use crate::alerts::{Alert, Alerts, Endpoint, ToPhones, send_test_alert};
use crate::phones::{Phone, UncheckedPhone};

const MAX_BODY_BYTES: usize = 10_000;

const PAGES: [(&str, &str, &[u8]); 6] = [
    (
        "/",
        "text/html; charset=utf-8",
        include_bytes!("../app/index.html"),
    ),
    (
        "/app.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../app/app.js"),
    ),
    (
        "/sw.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../app/sw.js"),
    ),
    (
        "/manifest.webmanifest",
        "application/manifest+json",
        include_bytes!("../app/manifest.webmanifest"),
    ),
    (
        "/icon-180.png",
        "image/png",
        include_bytes!("../app/icon-180.png"),
    ),
    (
        "/icon-512.png",
        "image/png",
        include_bytes!("../app/icon-512.png"),
    ),
];

pub struct App {
    pub alerts: Arc<Alerts<ToPhones>>,
    pub problem: Mutex<Option<String>>,
}

impl App {
    pub fn problem(&self) -> MutexGuard<'_, Option<String>> {
        self.problem.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Refusal {
    status: StatusCode,
    explanation: String,
}

impl Refusal {
    fn new(status: StatusCode, explanation: impl Into<String>) -> Self {
        Self {
            status,
            explanation: explanation.into(),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.explanation }))).into_response()
    }
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        eprintln!("the app hit an error: {error:#}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The PC hit an error. Its log has the details.",
        )
    }
}

type Answer = Result<Json<Value>, Refusal>;

pub fn start(port: u16, app: Arc<App>) -> anyhow::Result<()> {
    let runtime = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let listener = runtime
        .block_on(TcpListener::bind((Ipv4Addr::LOCALHOST, port)))
        .with_context(|| format!("cannot listen on port {port}"))?;
    let serve = async { axum::serve(listener, routes(app)).await };
    thread::spawn(move || runtime.block_on(serve));
    Ok(())
}

fn routes(app: Arc<App>) -> Router {
    let mut routes = Router::new()
        .route("/api/key", get(key))
        .route("/api/alerts", get(alerts))
        .route("/api/subscribe", post(subscribe))
        .route("/api/renew", post(renew))
        .route("/api/unsubscribe", post(unsubscribe))
        .route("/api/test", post(send_test));
    for (path, content_type, page) in PAGES {
        routes = routes.route(path, get(([(CONTENT_TYPE, content_type)], page)));
    }
    routes
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(from_fn(refuse_foreign_requests))
        .layer(map_response(never_stored))
        .with_state(app)
}

async fn refuse_foreign_requests(request: Request, next: Next) -> Result<Response, Refusal> {
    if !is_addressed_to_us(request.headers()) {
        let explanation = "Open this app by its Tailscale address.";
        return Err(Refusal::new(StatusCode::FORBIDDEN, explanation));
    }
    let may_change_something = !request.method().is_safe();
    if may_change_something && !brings_json(request.headers()) {
        return Err(Refusal::new(StatusCode::BAD_REQUEST, "Send JSON."));
    }
    Ok(next.run(request).await)
}

fn is_addressed_to_us(headers: &HeaderMap) -> bool {
    let address = header(headers, HOST).parse::<Authority>();
    address.is_ok_and(|address| {
        let name = address.host().to_ascii_lowercase();
        name.ends_with(".ts.net") || name == "localhost" || name == "127.0.0.1"
    })
}

fn brings_json(headers: &HeaderMap) -> bool {
    header(headers, CONTENT_TYPE).starts_with("application/json")
}

fn header(headers: &HeaderMap, name: HeaderName) -> &str {
    let value = headers.get(name);
    value.and_then(|value| value.to_str().ok()).unwrap_or("")
}

async fn never_stored(response: Response) -> impl IntoResponse {
    let headers = [
        (CACHE_CONTROL, "no-store"),
        (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, response)
}

async fn key(State(app): State<Arc<App>>) -> Json<Value> {
    Json(json!({ "publicKey": app.alerts.service.phones.keys().public_key }))
}

async fn alerts(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let list = alert_list(&app).to_string();
    let hash = digest(&SHA256, list.as_bytes());
    let tag = format!("\"{}\"", URL_SAFE_NO_PAD.encode(hash));
    if header(&headers, IF_NONE_MATCH) == tag {
        return (StatusCode::NOT_MODIFIED, [(ETAG, tag)]).into_response();
    }
    let described = [(CONTENT_TYPE, "application/json".to_owned()), (ETAG, tag)];
    (described, list).into_response()
}

fn alert_list(app: &App) -> Value {
    let record = app.alerts.record();
    let alerts: Vec<&Alert> = record.newest_first().collect();
    json!({
        "alerts": alerts,
        "lastId": record.last_id(),
        "problem": *app.problem(),
    })
}

async fn subscribe(State(app): State<Arc<App>>, Json(phone): Json<UncheckedPhone>) -> Answer {
    let phone = checked(phone)?;
    let endpoint = phone.endpoint().as_str().to_owned();
    if app.alerts.service.phones.add(phone)? {
        eprintln!("a phone turned alerts on");
    }
    Ok(renewal_request(&app, &endpoint))
}

fn renewal_request(app: &App, endpoint: &Endpoint) -> Json<Value> {
    let must_renew = app.alerts.service.phones.must_renew(endpoint);
    if let Some(phone) = must_renew {
        app.alerts.expect_renewal(phone, Timestamp::now());
    }
    Json(json!({ "mustRenew": must_renew.is_some() }))
}

fn checked(phone: UncheckedPhone) -> Result<Phone, Refusal> {
    let refused = |error: Error| Refusal::new(StatusCode::BAD_REQUEST, error.to_string());
    Phone::try_from(phone).map_err(refused)
}

#[derive(Deserialize)]
struct Renewal {
    replaces: Endpoint,
    #[serde(flatten)]
    phone: UncheckedPhone,
}

async fn renew(State(app): State<Arc<App>>, Json(renewal): Json<Renewal>) -> Answer {
    let phone = checked(renewal.phone)?;
    let endpoint = phone.endpoint().as_str().to_owned();
    app.alerts
        .renew(&renewal.replaces, phone, Timestamp::now())?;
    eprintln!("a phone renewed its subscription");
    Ok(renewal_request(&app, &endpoint))
}

#[derive(Deserialize)]
struct Unsubscribe {
    endpoint: String,
}

async fn unsubscribe(State(app): State<Arc<App>>, Json(phone): Json<Unsubscribe>) -> Answer {
    app.alerts.service.phones.remove(&phone.endpoint)?;
    eprintln!("a phone turned alerts off");
    Ok(Json(json!({})))
}

async fn send_test(State(app): State<Arc<App>>) -> Answer {
    let send = move || send_test_alert(&app.alerts.service, Timestamp::now());
    let outcome = spawn_blocking(send).await.map_err(Error::from)?;
    eprintln!("test alert: {}", outcome.summary());
    Ok(Json(json!(outcome)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::Record;
    use crate::phones::tests::{no_phones, phone, renewed_phone};
    use crate::saved::Saved;
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    fn app_without_phones() -> App {
        let to_phones = ToPhones::new(no_phones(), None).unwrap();
        let nothing_saved = Saved::only_in_memory(Record::default());
        let alerts = Alerts::new(to_phones, nothing_saved, Timestamp::now());
        App {
            alerts: Arc::new(alerts),
            problem: Mutex::default(),
        }
    }

    #[test]
    fn only_a_phone_that_used_up_its_hidden_push_is_asked_to_renew() {
        let app = Arc::new(app_without_phones());
        let routes = routes(Arc::clone(&app));
        let runtime = runtime::Builder::new_current_thread().build().unwrap();
        let is_asked = |path: &str, body: &Value| {
            let request = Request::post(path)
                .header(HOST, "localhost")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let answer = runtime.block_on(async {
                let answer = routes.clone().oneshot(request).await.unwrap();
                assert_eq!(answer.status(), StatusCode::OK);
                to_bytes(answer.into_body(), 1000).await.unwrap()
            });
            let answer: Value = serde_json::from_slice(&answer).unwrap();
            answer["mustRenew"].as_bool().unwrap()
        };
        let [old, mut renewed] = [phone(), renewed_phone()].map(|phone| json!(phone));
        assert!(!is_asked("/api/subscribe", &old));
        let endpoint = old["endpoint"].as_str().unwrap();
        let phones = &app.alerts.service.phones;
        assert!(phones.take_permit(phones.ids()[0]).unwrap().is_some());
        assert!(is_asked("/api/subscribe", &old));

        renewed["replaces"] = json!(endpoint);
        assert!(!is_asked("/api/renew", &renewed));
        assert!(!is_asked("/api/subscribe", &renewed));
        assert!(!is_asked("/api/subscribe", &old));
        let subscriptions = phones
            .ids()
            .into_iter()
            .map(|id| phones.current_subscription(id));
        assert_eq!(subscriptions.collect::<Vec<_>>(), [Some(renewed_phone())]);
    }

    #[test]
    fn requests_that_a_foreign_web_page_can_make_a_browser_send_are_refused() {
        let routes = routes(Arc::new(app_without_phones()));
        let runtime = runtime::Builder::new_current_thread().build().unwrap();
        let status = |host: &str, content_type: &str| {
            let request = Request::post("/api/test")
                .header(HOST, host)
                .header(CONTENT_TYPE, content_type)
                .body(Body::from("{}"))
                .unwrap();
            let answer = runtime.block_on(routes.clone().oneshot(request));
            answer.unwrap().status().as_u16()
        };
        for ours in ["MY-PC.tail1234.ts.net:8443", "localhost:8787"] {
            assert_eq!(status(ours, "application/json"), 200, "{ours}");
            assert_eq!(status(ours, "text/plain"), 400, "{ours}");
        }
        for foreign in ["attacker.example", "evil-ts.net", "pc.ts.net.evil.example"] {
            assert_eq!(status(foreign, "application/json"), 403, "{foreign}");
        }
    }

    #[test]
    fn alert_list_the_phone_already_has_is_not_sent_again() {
        let app = Arc::new(app_without_phones());
        let routes = routes(Arc::clone(&app));
        let runtime = runtime::Builder::new_current_thread().build().unwrap();
        let ask = |known_tag: &str| {
            let request = Request::get("/api/alerts")
                .header(HOST, "localhost")
                .header(IF_NONE_MATCH, known_tag)
                .body(Body::empty())
                .unwrap();
            let answer = runtime.block_on(routes.clone().oneshot(request)).unwrap();
            let tag = header(answer.headers(), ETAG).to_owned();
            let status = answer.status().as_u16();
            let body = runtime.block_on(to_bytes(answer.into_body(), usize::MAX));
            (status, tag, body.unwrap().len())
        };
        let (status, tag, length) = ask("");
        assert_eq!(status, 200);
        assert!(length > 0);
        assert_eq!(ask(&tag), (304, tag.clone(), 0));

        *app.problem() = Some("a problem".into());
        let (status, new_tag, _) = ask(&tag);
        assert_eq!(status, 200);
        assert_ne!(new_tag, tag);
    }
}
