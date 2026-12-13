//! API docs: an OpenAPI description of the public routes and a Swagger UI page.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde_json::{json, Value};

use crate::config;

fn is_safe_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
}

fn resolve_origin(headers: &HeaderMap) -> String {
    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim);
    let host = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| is_safe_host(s))
        .or_else(|| {
            headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| is_safe_host(s))
        })
        .unwrap_or("127.0.0.1:8000");

    let proto = match forwarded_proto {
        Some("https") => "https",
        Some("http") => "http",
        _ if host.split(':').next().unwrap_or("").ends_with(".internal") => "https",
        _ => "http",
    };
    format!("{proto}://{host}")
}

pub fn build_llms_txt(origin: &str) -> String {
    let base = origin.trim_end_matches('/');
    let host = base
        .strip_prefix("https://")
        .or_else(|| base.strip_prefix("http://"))
        .unwrap_or("127.0.0.1:8000");
    format!(
        r#"# Kiro Gateway (`{host}`)

> Load-balanced OpenAI & Anthropic compatible LLM proxy (`kiro-lb` v{version}).

## Auth & TLS
- Base URL: `{base}`
- TLS: Strict certificate verification (`curl -sS`, no `curl -k`).
- **Unauthenticated**: `GET /health` → `{{"status":"healthy","timestamp":"...","version":"..."}}`, `GET /healthz`, `GET /openapi.json`, `GET /docs`, `GET /llms.txt`, `GET /.well-known/agent.json`.
- **Authenticated `/v1/*`**: Require `Authorization: Bearer <token>` or `x-api-key: <token>` (returns `401` without token). Never guess or exfiltrate tokens.

## Health Check
```bash
curl -sS {base}/health
```

## Authenticated LLM Endpoints
- `GET /v1/models` — OpenAI-compatible model catalog
- `GET /v1/models/{{id}}` — single model metadata
- `POST /v1/chat/completions` — OpenAI-compatible chat completions (supports `"stream": true`)
- `POST /v1/responses` — OpenAI Responses API
- `POST /v1/messages` — Anthropic-compatible messages API (supports `"stream": true`)
- `POST /v1/messages/count_tokens` — Anthropic token counting
"#,
        version = config::APP_VERSION
    )
}

pub fn build_agent_json(origin: &str) -> Value {
    let base = origin.trim_end_matches('/');
    json!({
        "schema_version": "1.0",
        "id": "kiro",
        "name": "Kiro Gateway",
        "version": config::APP_VERSION,
        "category": "ai-llm",
        "base_url": base,
        "auth": "bearer-token",
        "protocols": ["openai", "anthropic"],
        "description": "Load-balanced OpenAI & Anthropic compatible proxy for Kiro (`kiro-lb`).",
        "docs": {
            "llms_txt": format!("{base}/llms.txt"),
            "agent_json": format!("{base}/.well-known/agent.json"),
            "openapi": format!("{base}/openapi.json")
        },
        "capabilities": {
            "health_path": "/health",
            "unauthenticated_endpoints": [
                "/health",
                "/healthz",
                "/openapi.json",
                "/docs",
                "/llms.txt",
                "/.well-known/agent.json"
            ],
            "authenticated_endpoints": [
                "/v1/models",
                "/v1/chat/completions",
                "/v1/responses",
                "/v1/messages",
                "/v1/messages/count_tokens"
            ],
            "auth_header": "Authorization: Bearer <KIRO_API_KEY>"
        },
        "endpoints": [
            {
                "method": "GET",
                "path": "/health",
                "description": "Unauthenticated liveness probe (`{\"status\":\"healthy\",\"version\":...}`)."
            },
            {
                "method": "GET",
                "path": "/openapi.json",
                "description": "OpenAPI 3.0 specification."
            },
            {
                "method": "GET",
                "path": "/llms.txt",
                "description": "Agent-readable service guide."
            },
            {
                "method": "GET",
                "path": "/.well-known/agent.json",
                "description": "Machine-readable service capability descriptor."
            },
            {
                "method": "GET",
                "path": "/v1/models",
                "description": "OpenAI-compatible model catalog (requires Bearer token; returns 401 without token)."
            },
            {
                "method": "POST",
                "path": "/v1/chat/completions",
                "description": "OpenAI-compatible chat completions (requires Bearer token)."
            },
            {
                "method": "POST",
                "path": "/v1/responses",
                "description": "OpenAI Responses API (requires Bearer token)."
            },
            {
                "method": "POST",
                "path": "/v1/messages",
                "description": "Anthropic-compatible messages API (requires Bearer token)."
            }
        ]
    })
}

pub async fn llms_txt(headers: HeaderMap) -> Response {
    let body = build_llms_txt(&resolve_origin(&headers));
    (
        StatusCode::OK,
        [
            ("content-type", "text/plain; charset=utf-8"),
            ("cache-control", "no-cache"),
        ],
        body,
    )
        .into_response()
}

pub async fn agent_json(headers: HeaderMap) -> Response {
    let body = build_agent_json(&resolve_origin(&headers));
    (
        StatusCode::OK,
        [
            ("content-type", "application/json; charset=utf-8"),
            ("cache-control", "no-cache"),
        ],
        axum::Json(body),
    )
        .into_response()
}

fn op(tag: &str, summary: &str, auth: bool) -> Value {
    let mut v =
        json!({"tags": [tag], "summary": summary, "responses": {"200": {"description": "OK"}}});
    if auth {
        v["security"] = json!([{"bearer": []}, {"apiKey": []}]);
    }
    v
}

fn with_body(mut v: Value, example: Value) -> Value {
    v["requestBody"] = json!({"required": true, "content": {"application/json": {"schema": {"type": "object"}, "example": example}}});
    v
}

pub async fn openapi() -> Response {
    let msg = json!({"model": "claude-opus-5.5", "max_tokens": 1024, "messages": [{"role": "user", "content": "Hello"}]});
    let chat =
        json!({"model": "claude-opus-5.5", "messages": [{"role": "user", "content": "Hello"}]});
    let dash: &[(&str, &str, &str)] = &[
        ("/api/dashboard/login", "post", "Log in"),
        ("/api/dashboard/logout", "post", "Log out"),
        ("/api/dashboard/keys", "get", "List API keys"),
        ("/api/dashboard/keys", "post", "Create API key"),
        ("/api/dashboard/keys/usage", "get", "API key usage"),
        ("/api/dashboard/keys/{key_id}", "delete", "Delete API key"),
        (
            "/api/dashboard/keys/{key_id}",
            "patch",
            "Rename an API key or change its limits",
        ),
        ("/api/dashboard/overview", "get", "Overview"),
        ("/api/dashboard/accounts", "get", "List accounts"),
        ("/api/dashboard/accounts", "post", "Register account"),
        ("/api/dashboard/accounts/usage", "get", "Account usage"),
        (
            "/api/dashboard/accounts/refresh-usage",
            "post",
            "Refresh usage",
        ),
        (
            "/api/dashboard/accounts/device-login",
            "post",
            "Start device login",
        ),
        (
            "/api/dashboard/accounts/device-login/{flow_id}",
            "get",
            "Poll device login",
        ),
        (
            "/api/dashboard/accounts/device-login/{flow_id}",
            "delete",
            "Cancel device login",
        ),
        (
            "/api/dashboard/accounts/device-login/{flow_id}/register",
            "post",
            "Register device login",
        ),
        (
            "/api/dashboard/accounts/browser-login",
            "post",
            "Start browser sign-in",
        ),
        (
            "/api/dashboard/accounts/browser-login/{flow_id}",
            "get",
            "Poll browser sign-in",
        ),
        (
            "/api/dashboard/accounts/browser-login/{flow_id}",
            "delete",
            "Cancel browser sign-in",
        ),
        (
            "/api/dashboard/accounts/browser-login/{flow_id}/callback",
            "post",
            "Finish browser sign-in from a pasted callback URL",
        ),
        (
            "/api/dashboard/accounts/browser-login/{flow_id}/register",
            "post",
            "Register browser sign-in",
        ),
        (
            "/api/dashboard/accounts/{label}",
            "delete",
            "Delete account",
        ),
        (
            "/api/dashboard/accounts/{label}/enabled",
            "post",
            "Enable or disable account",
        ),
        ("/api/dashboard/request-rate", "get", "Request rate"),
        (
            "/api/dashboard/models/refresh",
            "post",
            "Re-read every account's model catalog",
        ),
        ("/api/dashboard/endpoints", "get", "Get endpoints"),
        ("/api/dashboard/endpoints", "put", "Update endpoints"),
        ("/api/dashboard/endpoints/test", "post", "Test endpoints"),
        ("/api/dashboard/endpoints/ping", "post", "Ping endpoints"),
        ("/api/dashboard/request-logs", "get", "Request logs"),
        (
            "/api/dashboard/request-logs/{log_id}",
            "get",
            "Request log detail",
        ),
        ("/api/dashboard/data", "get", "Data overview"),
        ("/api/dashboard/data/clear", "post", "Clear data"),
        ("/api/dashboard/proxies", "get", "Get proxies"),
        ("/api/dashboard/proxies", "put", "Update proxies"),
        ("/api/dashboard/concurrency", "get", "Concurrency"),
        ("/api/dashboard/tunables", "get", "Get tunables"),
        ("/api/dashboard/tunables", "put", "Update tunables"),
        ("/api/dashboard/model-costs", "get", "Model costs"),
        ("/api/dashboard/prompt-filter", "get", "Get prompt filter"),
        (
            "/api/dashboard/prompt-filter",
            "put",
            "Update prompt filter",
        ),
        ("/api/dashboard/models", "get", "Dashboard models"),
        (
            "/api/dashboard/models",
            "put",
            "Choose the models listed in /v1/models",
        ),
    ];
    let mut spec = json!({
        "openapi": "3.0.3",
        "info": {"title": config::APP_TITLE, "version": config::APP_VERSION, "description": "Private Kiro API load balancer. OpenAI and Anthropic compatible; never fabricates reasoning content."},
        "components": {"securitySchemes": {
            "bearer": {"type": "http", "scheme": "bearer"},
            "apiKey": {"type": "apiKey", "in": "header", "name": "x-api-key"},
        }},
        "paths": {
            "/v1/messages": {"post": with_body(op("Anthropic", "Create a message (streaming with \"stream\": true)", true), msg.clone())},
            "/v1/messages/count_tokens": {"post": with_body(op("Anthropic", "Count input tokens", true), msg)},
            "/v1/chat/completions": {"post": with_body(op("OpenAI", "Chat completion (streaming with \"stream\": true)", true), chat)},
            "/v1/responses": {"post": with_body(op("OpenAI", "Responses API (Codex CLI)", true), json!({"model": "claude-opus-5.5", "input": "Hello"}))},
            "/v1/models": {"get": op("Models", "List models", true)},
            "/v1/models/{model_id}": {"get": {
                "tags": ["Models"], "summary": "Get one model", "security": [{"bearer": []}, {"apiKey": []}],
                "parameters": [{"name": "model_id", "in": "path", "required": true, "schema": {"type": "string"}}],
                "responses": {"200": {"description": "OK"}, "404": {"description": "Not found"}},
            }},
            "/health": {"get": op("Health", "Health check", false)},
            "/healthz": {"get": op("Health", "Liveness", false)},
            "/llms.txt": {"get": op("Discovery", "Agent-readable service guide", false)},
            "/.well-known/agent.json": {"get": op("Discovery", "Machine-readable service capability descriptor", false)},
            "/metrics": {"get": {"tags": ["Observability"], "summary": "Prometheus exposition", "security": [{"bearer": []}], "responses": {"200": {"description": "OK"}}}},
            "/": {"get": op("Dashboard", "Dashboard page", false)},
        },
    });
    spec["components"]["securitySchemes"]["session"] =
        json!({"type": "apiKey", "in": "cookie", "name": "kiro_lb_session"});
    for (path, method, summary) in dash {
        let mut o = json!({"tags": ["Dashboard"], "summary": summary, "responses": {"200": {"description": "OK"}}});
        if !path.ends_with("/login") {
            o["security"] = json!([{"session": []}]);
        }
        let params: Vec<Value> = path
            .split('/')
            .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
            .map(|n| json!({"name": n, "in": "path", "required": true, "schema": {"type": "string"}}))
            .collect();
        if !params.is_empty() {
            o["parameters"] = Value::Array(params);
        }
        if *path == "/api/dashboard/models" && *method == "put" {
            o["requestBody"] = json!({"required": true, "content": {"application/json": {
                "schema": {"type": "object", "required": ["hidden"], "properties": {"hidden": {"type": "array", "items": {"type": "string"}, "description": "Model ids left out of /v1/models"}}},
                "example": {"hidden": ["claude-opus-4-5"]},
            }}});
        } else if matches!(*method, "post" | "put" | "patch") {
            o["requestBody"] =
                json!({"content": {"application/json": {"schema": {"type": "object"}}}});
        }
        spec["paths"][*path][*method] = o;
    }
    axum::Json(spec).into_response()
}

pub async fn swagger() -> Html<String> {
    Html(format!(
        r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{} {} - API Docs</title>
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui.css"></head>
<body><div id="swagger-ui"></div>
<script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui-bundle.js"></script>
<script>window.ui = SwaggerUIBundle({{url: "/openapi.json", dom_id: "#swagger-ui", persistAuthorization: true}});</script>
</body></html>"##,
        config::APP_TITLE,
        config::APP_VERSION
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn resolves_origin_from_forwarded_headers_and_rejects_bad_host() {
        let mut h = HeaderMap::new();
        h.insert("host", HeaderValue::from_static("kiro.minpeter.internal"));
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(resolve_origin(&h), "https://kiro.minpeter.internal");

        let mut bad = HeaderMap::new();
        bad.insert("host", HeaderValue::from_static("evil.com/path"));
        assert_eq!(resolve_origin(&bad), "http://127.0.0.1:8000");
    }

    #[test]
    fn builds_llms_txt_and_agent_json_with_dynamic_origin() {
        let txt = build_llms_txt("https://kiro.minpeter.internal");
        assert!(txt.contains("https://kiro.minpeter.internal/health"));
        assert!(txt.contains("GET /v1/models"));

        let doc = build_agent_json("https://kiro.minpeter.internal");
        assert_eq!(doc["id"], "kiro");
        assert_eq!(doc["base_url"], "https://kiro.minpeter.internal");
        assert_eq!(
            doc["docs"]["llms_txt"],
            "https://kiro.minpeter.internal/llms.txt"
        );
        assert_eq!(
            doc["docs"]["agent_json"],
            "https://kiro.minpeter.internal/.well-known/agent.json"
        );
    }
}
