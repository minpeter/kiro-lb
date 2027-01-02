mod common;

use axum::body::Body;
use axum::http::Request;
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use hmac::{Hmac, Mac};
use kiro_lb::pool::AccountManager;
use sha2::Sha256;
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const ROOT: &str = "root-secret-key";
const SCRAPE: &str = "scrape-token";
const PASSWORD: &str = "dashboard-secret";

fn headers(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
    let mut h = axum::http::HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    h
}

fn never_ending_body() -> Body {
    Body::from_stream(futures_util::stream::pending::<
        Result<bytes::Bytes, std::io::Error>,
    >())
}

async fn status(app: &Router, req: Request<Body>) -> u16 {
    tokio::time::timeout(Duration::from_secs(5), app.clone().oneshot(req))
        .await
        .expect("the request was answered without reading the body")
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn exposed_gateway_rejects_before_reading_bodies_and_trusts_only_configured_hops() {
    common::data_dir("production-hardening");
    std::env::set_var("PROXY_API_KEY", ROOT);
    std::env::set_var("METRICS_TOKEN", SCRAPE);
    std::env::set_var("DASHBOARD_AUTH", "true");
    std::env::set_var("DASHBOARD_PASSWORD", PASSWORD);
    std::env::set_var("TRUSTED_PROXIES", "127.0.0.1,::1,10.0.0.0/8");
    kiro_lb::store::initialize().unwrap();

    let peer = |ip: &str| Some(SocketAddr::new(ip.parse().unwrap(), 4000));
    let forged = headers(&[("x-forwarded-for", "6.6.6.6")]);
    assert_eq!(
        kiro_lb::app::client_ip(&forged, peer("203.0.113.9")).as_deref(),
        Some("203.0.113.9"),
        "a direct client cannot pick its own address"
    );
    let proxied = headers(&[("x-forwarded-for", "6.6.6.6, 198.51.100.7, 10.1.2.3")]);
    assert_eq!(
        kiro_lb::app::client_ip(&proxied, peer("127.0.0.1")).as_deref(),
        Some("198.51.100.7"),
        "behind trusted proxies the right-most untrusted hop is the client"
    );
    assert_eq!(
        kiro_lb::app::client_ip(&axum::http::HeaderMap::new(), peer("127.0.0.1")).as_deref(),
        Some("127.0.0.1")
    );

    let http = reqwest::Client::new();
    let state = common::state(AccountManager::new(http.clone()), &http, false);

    let v1 = Router::new()
        .route("/v1/messages", post(kiro_lb::routes_v1::messages))
        .route(
            "/v1/chat/completions",
            post(kiro_lb::routes_v1::chat_completions),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            kiro_lb::app::data_plane_middleware,
        ))
        .with_state(state.clone());
    for path in ["/v1/messages", "/v1/chat/completions"] {
        let req = Request::post(path)
            .header("content-type", "application/json")
            .header("x-api-key", "klb_wrong")
            .body(never_ending_body())
            .unwrap();
        assert_eq!(status(&v1, req).await, 401, "{path}");
    }

    let (data_key, _) =
        kiro_lb::dashboard_store::create_data_api_key("friend", Default::default(), None).unwrap();
    let metrics = Router::new()
        .route("/metrics", get(kiro_lb::routes_dashboard::metrics))
        .with_state(state.clone());
    for (token, want) in [
        (data_key.as_str(), 401),
        (ROOT, 200),
        (SCRAPE, 200),
        ("", 401),
    ] {
        let req = Request::get("/metrics")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&metrics, req).await, want, "metrics with {token:?}");
    }

    let login = kiro_lb::routes_dashboard::login(
        headers(&[("content-type", "application/json")]),
        bytes::Bytes::from(format!("{{\"password\":\"{PASSWORD}\"}}")),
    )
    .await;
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let dashboard = Router::new()
        .route(
            "/api/dashboard/keys",
            get(kiro_lb::routes_dashboard::list_keys).post(kiro_lb::routes_dashboard::create_key),
        )
        .route(
            "/api/dashboard/login",
            post(kiro_lb::routes_dashboard::login),
        )
        .route(
            "/api/dashboard/logout",
            post(kiro_lb::routes_dashboard::logout),
        )
        .layer(axum::middleware::from_fn(
            kiro_lb::routes_dashboard::dashboard_guard,
        ));
    let request = |cookie: Option<&str>, site: Option<&str>, kind: &str, body: Body| {
        let mut b = Request::post("/api/dashboard/keys").header("content-type", kind);
        if let Some(c) = cookie {
            b = b.header("cookie", c);
        }
        if let Some(s) = site {
            b = b.header("sec-fetch-site", s);
        }
        b.body(body).unwrap()
    };
    assert_eq!(
        status(
            &dashboard,
            request(None, None, "application/json", never_ending_body())
        )
        .await,
        401,
        "no session: refused before the body is read"
    );
    assert_eq!(
        status(
            &dashboard,
            request(
                Some(&cookie),
                Some("same-site"),
                "application/json",
                Body::from("{}")
            )
        )
        .await,
        403,
        "a sibling subdomain cannot use the operator's session"
    );
    assert_eq!(
        status(
            &dashboard,
            request(
                Some(&cookie),
                Some("same-origin"),
                "text/plain",
                Body::from("{}")
            )
        )
        .await,
        415,
        "a form post cannot reach a state-changing route"
    );
    assert_eq!(
        status(
            &dashboard,
            request(
                Some(&cookie),
                Some("same-origin"),
                "application/json",
                Body::from(vec![b' '; 9 * 1024 * 1024])
            )
        )
        .await,
        413
    );
    assert_eq!(
        status(
            &dashboard,
            request(
                Some(&cookie),
                Some("same-origin"),
                "application/json; charset=utf-8",
                Body::from("{\"name\":\"ok\"}")
            )
        )
        .await,
        200,
        "the dashboard's own requests still work"
    );
    let oversized_login = Request::post("/api/dashboard/login")
        .header("content-type", "application/json")
        .body(Body::from(vec![b' '; 128 * 1024]))
        .unwrap();
    assert_eq!(status(&dashboard, oversized_login).await, 413);

    // ----- CWE-613: server-side dashboard session revocation -----------------
    let get_keys = |cookie_hdr: &str| {
        Request::get("/api/dashboard/keys")
            .header("cookie", cookie_hdr)
            .body(Body::empty())
            .unwrap()
    };
    let post_logout = |cookie_hdr: Option<&str>| {
        let mut b =
            Request::post("/api/dashboard/logout").header("content-type", "application/json");
        if let Some(c) = cookie_hdr {
            b = b.header("cookie", c);
        }
        b.body(Body::from("{}")).unwrap()
    };
    let hmac_b64 = |msg: &str| {
        let mut mac = Hmac::<Sha256>::new_from_slice(PASSWORD.as_bytes()).unwrap();
        mac.update(msg.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    };

    // 1. Active session accesses protected admin endpoint.
    assert_eq!(status(&dashboard, get_keys(&cookie)).await, 200);

    // Parse active cookie parts: kiro_lb_session={sid}.{expires}.{sig}
    let raw_token = cookie.strip_prefix("kiro_lb_session=").unwrap();
    let parts: Vec<&str> = raw_token.split('.').collect();
    assert_eq!(
        parts.len(),
        3,
        "session cookie must be 3-part sid.expires.sig"
    );
    let (active_sid, active_expires, active_sig) = (parts[0], parts[1], parts[2]);

    // 2. Legacy 2-part "{expires}.{sig}" cookie is rejected even with valid password HMAC.
    let future_exp = kiro_lb::store::now_i64() + 3600;
    let legacy_cookie = format!(
        "kiro_lb_session={future_exp}.{}",
        hmac_b64(&future_exp.to_string())
    );
    assert_eq!(
        status(&dashboard, get_keys(&legacy_cookie)).await,
        401,
        "legacy 2-part cookie must be rejected"
    );

    // 3. Forged session_id cookies (tampered sid OR unpersisted sid with valid HMAC) are rejected.
    let tampered_sid_cookie = format!("kiro_lb_session=forged-sid.{active_expires}.{active_sig}");
    assert_eq!(
        status(&dashboard, get_keys(&tampered_sid_cookie)).await,
        401,
        "tampered session_id must be rejected"
    );
    let ghost_payload = format!("ghost-session-id.{future_exp}");
    let ghost_signed_cookie = format!(
        "kiro_lb_session={ghost_payload}.{}",
        hmac_b64(&ghost_payload)
    );
    assert_eq!(
        status(&dashboard, get_keys(&ghost_signed_cookie)).await,
        401,
        "signed cookie without an active server-side session row must be rejected"
    );

    // 4. Logout with a forged signature must NOT revoke another user's active session.
    let forged_logout_cookie = format!("kiro_lb_session={active_sid}.{active_expires}.AAAAforged");
    let forged_logout_res = dashboard
        .clone()
        .oneshot(post_logout(Some(&forged_logout_cookie)))
        .await
        .unwrap();
    assert_eq!(forged_logout_res.status().as_u16(), 200);
    assert!(
        forged_logout_res.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0"),
        "logout still clears client cookie"
    );
    assert_eq!(
        status(&dashboard, get_keys(&cookie)).await,
        200,
        "forged-signature logout must not revoke victim's active session"
    );

    // Logout with no cookie or expired cookie still succeeds cleanly with 200 + Max-Age=0.
    assert_eq!(status(&dashboard, post_logout(None)).await, 200);
    let expired_exp = kiro_lb::store::now_i64() - 60;
    let expired_payload = format!("expired-sid.{expired_exp}");
    let expired_cookie = format!(
        "kiro_lb_session={expired_payload}.{}",
        hmac_b64(&expired_payload)
    );
    assert_eq!(
        status(&dashboard, post_logout(Some(&expired_cookie))).await,
        200
    );

    // 5. Real logout revokes the session server-side; reusing the old cookie gets 401.
    assert_eq!(status(&dashboard, post_logout(Some(&cookie))).await, 200);
    assert_eq!(
        status(&dashboard, get_keys(&cookie)).await,
        401,
        "logged-out cookie must be rejected on reuse"
    );

    // 6. Re-login issues a new session; old cookie stays 401, only new cookie gets 200.
    let relogin = kiro_lb::routes_dashboard::login(
        headers(&[("content-type", "application/json")]),
        bytes::Bytes::from(format!("{{\"password\":\"{PASSWORD}\"}}")),
    )
    .await;
    assert_eq!(relogin.status().as_u16(), 200);
    let new_cookie = relogin.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_ne!(new_cookie, cookie);
    assert_eq!(
        status(&dashboard, get_keys(&cookie)).await,
        401,
        "previously revoked cookie stays 401 after re-login"
    );
    assert_eq!(
        status(&dashboard, get_keys(&new_cookie)).await,
        200,
        "new session cookie succeeds"
    );

    // 7. Expired sessions are pruned when a new session is created.
    let past = kiro_lb::store::now_i64() - 10;
    kiro_lb::dashboard_store::create_dashboard_session("stale-session-to-prune", past).unwrap();
    assert!(!kiro_lb::dashboard_store::dashboard_session_active(
        "stale-session-to-prune",
        kiro_lb::store::now_i64()
    ));
    let _ = kiro_lb::routes_dashboard::login(
        headers(&[("content-type", "application/json")]),
        bytes::Bytes::from(format!("{{\"password\":\"{PASSWORD}\"}}")),
    )
    .await;
    let remaining_stale: i64 = kiro_lb::store::with(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM dashboard_sessions WHERE session_id = 'stale-session-to-prune'",
            [],
            |r| r.get(0),
        )
    })
    .unwrap();
    assert_eq!(remaining_stale, 0, "expired session row must be pruned");
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn spawn_gateway(dir: &std::path::Path, port: u16) -> ChildGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kirolb"));
    cmd.current_dir(dir)
        .env("PROXY_API_KEY", ROOT)
        .env("DASHBOARD_AUTH", "true")
        .env("DASHBOARD_PASSWORD", PASSWORD)
        .env("SERVER_HOST", "127.0.0.1")
        .env("SERVER_PORT", port.to_string())
        .env("DASHBOARD_DATA_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let guard = ChildGuard(cmd.spawn().unwrap());

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let health_url = format!("http://127.0.0.1:{port}/health");
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if let Ok(r) = client.get(&health_url).send().await {
            if r.status().as_u16() == 200 {
                return guard;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("gateway did not become healthy on port {port}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dashboard_session_revocation_persists_across_server_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // Start server instance #1, log in twice, and log out session A while keeping session B active.
    let port1 = free_port();
    let server1 = spawn_gateway(dir.path(), port1).await;
    let base1 = format!("http://127.0.0.1:{port1}");

    let login = |base: &str| {
        let client = client.clone();
        let url = format!("{base}/api/dashboard/login");
        async move {
            let res = client
                .post(&url)
                .header("content-type", "application/json")
                .body(format!("{{\"password\":\"{PASSWORD}\"}}"))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status().as_u16(), 200);
            res.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        }
    };

    let cookie_a = login(&base1).await;
    let cookie_b = login(&base1).await;
    assert_ne!(cookie_a, cookie_b);

    for c in [&cookie_a, &cookie_b] {
        let res = client
            .get(format!("{base1}/api/dashboard/keys"))
            .header("cookie", c)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 200);
    }

    // Revoke session A via logout.
    let logout_res = client
        .post(format!("{base1}/api/dashboard/logout"))
        .header("content-type", "application/json")
        .header("cookie", &cookie_a)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(logout_res.status().as_u16(), 200);

    // Confirm session A is 401 and session B is still 200 before restart.
    assert_eq!(
        client
            .get(format!("{base1}/api/dashboard/keys"))
            .header("cookie", &cookie_a)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );
    assert_eq!(
        client
            .get(format!("{base1}/api/dashboard/keys"))
            .header("cookie", &cookie_b)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );

    // Stop instance #1 and start instance #2 against the same SQLite database (true SQLite reopen).
    drop(server1);
    let port2 = free_port();
    let _server2 = spawn_gateway(dir.path(), port2).await;
    let base2 = format!("http://127.0.0.1:{port2}");

    assert_eq!(
        client
            .get(format!("{base2}/api/dashboard/keys"))
            .header("cookie", &cookie_a)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401,
        "revoked session must remain 401 after SQLite reopen / server restart"
    );
    assert_eq!(
        client
            .get(format!("{base2}/api/dashboard/keys"))
            .header("cookie", &cookie_b)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200,
        "active session must remain 200 after SQLite reopen / server restart"
    );
}
