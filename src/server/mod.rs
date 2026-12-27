pub mod hub;
pub mod webrtc;
pub mod ws;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Query, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::security::auth::{
    AuthError, AuthManager, is_allowed_source_ip, validate_ws_origin,
};
use crate::server::hub::Hub;

const INDEX_HTML: &str = include_str!("../../web/index.html");
const APP_JS: &str = include_str!("../../web/app.js");
const STYLE_CSS: &str = include_str!("../../web/style.css");

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<AuthManager>,
    pub hub: Arc<Hub>,
    pub allow_non_private: bool,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/app.js", get(js_handler))
        .route("/style.css", get(css_handler))
        .route("/api/auth/status", get(auth_status_handler))
        .route("/api/auth/pin", post(pin_login_handler))
        .route("/ws", get(ws_upgrade_handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            lan_ip_filter_middleware,
        ))
        .with_state(state)
}

async fn lan_ip_filter_middleware(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if !is_allowed_source_ip(addr.ip(), state.allow_non_private) {
        warn!(peer_ip = %addr.ip(), "blocked non-private LAN source IP");
        return (
            StatusCode::FORBIDDEN,
            "Access restricted to private LAN addresses",
        )
            .into_response();
    }
    next.run(request).await
}

#[derive(Debug, Deserialize)]
struct IndexQuery {
    t: Option<String>,
}

async fn index_handler(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<IndexQuery>,
) -> Response {
    if let Some(token) = query.t.as_deref() {
        match state.auth.exchange_qr_token(token) {
            Ok(session_token) => {
                let mut resp = Redirect::to("/").into_response();
                let cookie = AuthManager::build_set_cookie_header(&session_token);
                if let Ok(val) = HeaderValue::from_str(&cookie) {
                    resp.headers_mut().append(header::SET_COOKIE, val);
                }
                return resp;
            }
            Err(err) => {
                let ua = header_str(&headers, header::USER_AGENT).unwrap_or("-");
                println!(
                    "[!] QR auth failed from {} ({:?}) [{}]",
                    addr.ip(),
                    err,
                    ua
                );
                warn!(peer_ip = %addr.ip(), ?err, "QR token exchange rejected");
                return Redirect::to("/?err=qr_invalid").into_response();
            }
        }
    }

    let mut resp = Html(INDEX_HTML).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    resp
}

async fn js_handler() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store, max-age=0"),
        ],
        APP_JS,
    )
}

async fn css_handler() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store, max-age=0"),
        ],
        STYLE_CSS,
    )
}

#[derive(Serialize)]
struct AuthStatusResponse {
    authenticated: bool,
}

async fn auth_status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Json<AuthStatusResponse> {
    let cookie = header_str(&headers, header::COOKIE);
    let authenticated = state.auth.validate_session_cookie(cookie);
    Json(AuthStatusResponse { authenticated })
}

#[derive(Deserialize)]
struct PinRequest {
    pin: String,
}

#[derive(Serialize)]
struct PinErrorResponse {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    remaining_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_secs: Option<u64>,
}

async fn pin_login_handler(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<PinRequest>,
) -> Response {
    match state.auth.verify_pin(addr.ip(), &body.pin) {
        Ok(session_token) => {
            let mut resp = (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response();
            let cookie = AuthManager::build_set_cookie_header(&session_token);
            if let Ok(val) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().append(header::SET_COOKIE, val);
            }
            resp
        }
        Err(AuthError::InvalidPin { remaining_attempts }) => {
            let ua = header_str(&headers, header::USER_AGENT).unwrap_or("-");
            println!(
                "[!] Invalid PIN from {} ({remaining_attempts} attempts left) [{ua}]",
                addr.ip()
            );
            (
                StatusCode::UNAUTHORIZED,
                Json(PinErrorResponse {
                    error: "invalid_pin",
                    remaining_attempts: Some(remaining_attempts),
                    retry_after_secs: None,
                }),
            )
                .into_response()
        }
        Err(AuthError::RateLimited { retry_after_secs }) => {
            println!(
                "[!] PIN rate limit triggered for {} (locked for {retry_after_secs}s)",
                addr.ip()
            );
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(PinErrorResponse {
                    error: "rate_limited",
                    remaining_attempts: None,
                    retry_after_secs: Some(retry_after_secs),
                }),
            )
                .into_response();
            if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            resp
        }
        Err(_) => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn ws_upgrade_handler(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let host = header_str(&headers, header::HOST);
    let origin = header_str(&headers, header::ORIGIN);
    if !validate_ws_origin(host, origin) {
        warn!(peer_ip = %addr.ip(), ?host, ?origin, "rejected cross-origin WebSocket upgrade");
        return (StatusCode::FORBIDDEN, "Invalid WebSocket Origin").into_response();
    }

    let cookie = header_str(&headers, header::COOKIE);
    if !state.auth.validate_session_cookie(cookie) {
        return (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    }

    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };

    let ua = header_str(&headers, header::USER_AGENT)
        .unwrap_or("unknown")
        .to_string();
    let guard = match state.hub.try_acquire_viewer(addr.ip(), ua) {
        Ok(g) => g,
        Err(active) => {
            println!(
                "[!] Rejected viewer {}: max clients reached ({active}/{})",
                addr.ip(),
                state.hub.max_clients()
            );
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "Maximum connected viewers reached",
            )
                .into_response();
        }
    };

    let hub = Arc::clone(&state.hub);
    ws.on_upgrade(move |socket| ws::handle_socket(socket, hub, guard))
        .into_response()
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    use axum::body::Body;
    use tower::ServiceExt;

    use crate::capture::CaptureTarget;
    use crate::encode::PipelineConfig;
    use crate::server::hub::HubConfig;

    fn make_app(allow_non_private: bool) -> (Router, Arc<AuthManager>) {
        let auth = Arc::new(AuthManager::new());
        let hub = Hub::new(HubConfig {
            max_clients: 1,
            initial_config: PipelineConfig {
                max_width: 1920,
                max_height: 720,
                quality: 75,
                max_fps: 60,
            },
            initial_target: CaptureTarget::Monitor(0),
            initial_monitors: vec![],
            webrtc_enabled: true,
            audio_enabled: true,
            audio_config: crate::audio::AudioConfig::default(),
            candidate_ips: vec![Ipv4Addr::new(192, 168, 1, 42)],
            control_available: false,
        });
        let router = build_router(AppState {
            auth: Arc::clone(&auth),
            hub,
            allow_non_private,
        });
        (router, auth)
    }

    fn with_peer(mut req: Request<Body>, ip: Ipv4Addr) -> Request<Body> {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(IpAddr::V4(ip), 54321)));
        req
    }

    #[tokio::test]
    async fn qr_token_redirects_sets_cookie_and_revokes_on_reuse() {
        let (app, auth) = make_app(false);
        let token = auth.current_secrets().qr_token;
        let lan_ip = Ipv4Addr::new(192, 168, 1, 15);

        let req1 = with_peer(
            Request::builder()
                .uri(format!("/?t={token}"))
                .body(Body::empty())
                .unwrap(),
            lan_ip,
        );
        let resp1 = app.clone().oneshot(req1).await.unwrap();
        assert_eq!(resp1.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp1.headers().get(header::LOCATION).unwrap(), "/");
        let set_cookie = resp1
            .headers()
            .get(header::SET_COOKIE)
            .expect("session cookie set")
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));

        // Reusing the same QR token must redirect to error without setting a cookie.
        let req2 = with_peer(
            Request::builder()
                .uri(format!("/?t={token}"))
                .body(Body::empty())
                .unwrap(),
            lan_ip,
        );
        let resp2 = app.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp2.headers().get(header::LOCATION).unwrap(),
            "/?err=qr_invalid"
        );
        assert!(resp2.headers().get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn sixth_wrong_pin_returns_429() {
        let (app, auth) = make_app(false);
        let lan_ip = Ipv4Addr::new(192, 168, 1, 20);
        let wrong = if auth.current_secrets().pin == "000000" {
            "111111"
        } else {
            "000000"
        };

        for i in 1..=6 {
            let req = with_peer(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/pin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(r#"{{"pin":"{wrong}"}}"#)))
                    .unwrap(),
                lan_ip,
            );
            let resp = app.clone().oneshot(req).await.unwrap();
            if i < 5 {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            } else {
                assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            }
        }
    }

    #[tokio::test]
    async fn cross_origin_ws_rejected_with_403() {
        let (app, _auth) = make_app(false);
        let lan_ip = Ipv4Addr::new(192, 168, 1, 30);

        let req = with_peer(
            Request::builder()
                .uri("/ws")
                .header(header::HOST, "192.168.1.42:8787")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .unwrap(),
            lan_ip,
        );
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn public_ip_rejected_with_403() {
        let (app, _auth) = make_app(false);
        let req = with_peer(
            Request::builder().uri("/").body(Body::empty()).unwrap(),
            Ipv4Addr::new(8, 8, 8, 8),
        );
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
