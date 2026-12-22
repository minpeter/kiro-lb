//! Opt-in live verification against Leaseline OpenAI-compatible API (DeepSeek & Solar).
//!
//! Run with: `RUN_LIVE_LEASELINE=1 cargo test --test live_leaseline -- --ignored --nocapture`
//!
//! Reads `providers.leaseline.settings.{baseURL, apiKey}` from `~/.config/opencode/opencode.json`.
//! NEVER prints, logs, or echoes the API key.

use futures_util::StreamExt;
use kiro_lb::convert_anthropic::convert_tools as convert_anthropic_tools;
use kiro_lb::convert_openai::convert_tools as convert_openai_tools;
use kiro_lb::convert_responses::{
    chat_completion_to_responses, responses_request_to_chat_with_tools,
};
use kiro_lb::stream_core::StreamError;
use kiro_lb::stream_responses;
use kiro_lb::tool_schema::{
    unified_tool_to_openai_wire, validate_arguments_against_source, TargetProfile,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

struct LeaselineConfig {
    base_url: String,
    api_key: String,
}

fn load_leaseline_config() -> LeaselineConfig {
    assert_eq!(
        std::env::var("RUN_LIVE_LEASELINE").ok().as_deref(),
        Some("1"),
        "Set RUN_LIVE_LEASELINE=1 when running --ignored live_leaseline tests"
    );
    let home = std::env::var("HOME").expect("HOME env var must be set");
    let path = PathBuf::from(home).join(".config/opencode/opencode.json");
    let text = std::fs::read_to_string(&path).expect("failed to read opencode.json");
    let doc: Value = serde_json::from_str(&text).expect("failed to parse opencode.json");
    let settings = doc
        .pointer("/providers/leaseline/settings")
        .expect("providers.leaseline.settings missing");
    let base_url = settings
        .get("baseURL")
        .and_then(Value::as_str)
        .expect("providers.leaseline.settings.baseURL missing")
        .trim_end_matches('/')
        .to_owned();
    let api_key = settings
        .get("apiKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .expect("providers.leaseline.settings.apiKey missing")
        .to_owned();
    LeaselineConfig { base_url, api_key }
}

fn build_anthropic_and_responses_tools() -> (
    Vec<Value>,
    Value,
    Value,
    kiro_lb::convert_responses::ResponsesShape,
) {
    // 1. Anthropic-origin tools: genuine no-arg closed tool + structured closed tool with optional/enum/array/nested object.
    let no_arg_source = json!({
        "type": "object",
        "properties": {},
        "required": [],
        "additionalProperties": false
    });
    let ticket_source = json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "description": "Short issue title."},
            "priority": {"type": "string", "enum": ["low", "medium", "high"], "description": "Severity level."},
            "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional labels."},
            "assignee": {
                "type": "object",
                "properties": {"handle": {"type": "string"}},
                "required": ["handle"],
                "additionalProperties": false
            }
        },
        "required": ["title", "priority"],
        "additionalProperties": false
    });
    let anthropic_tools_input = json!([
        {
            "name": "get_server_time",
            "description": "Return the current UTC server timestamp. Takes no arguments.",
            "input_schema": no_arg_source
        },
        {
            "name": "create_ticket",
            "description": "Create a bug ticket with title, priority, optional tags, and optional assignee.",
            "input_schema": ticket_source
        }
    ]);
    let unified_anth = convert_anthropic_tools(Some(&anthropic_tools_input), false).unwrap();

    // 2. OpenAI Responses-origin tools: colliding namespaces + custom freeform tool.
    let responses_req = json!({
        "model": "test",
        "input": "Call billing.lookup with id='INV-42'.",
        "tools": [
            {
                "type": "namespace",
                "name": "billing",
                "tools": [{
                    "type": "function",
                    "name": "lookup",
                    "description": "Look up a billing invoice by invoice ID.",
                    "parameters": {
                        "type": "object",
                        "properties": {"id": {"type": "string", "description": "Invoice identifier."}},
                        "required": ["id"],
                        "additionalProperties": false
                    }
                }]
            },
            {
                "type": "namespace",
                "name": "crm",
                "tools": [{
                    "type": "function",
                    "name": "lookup",
                    "description": "Look up a CRM customer record by customer ID.",
                    "parameters": {
                        "type": "object",
                        "properties": {"id": {"type": "string", "description": "Customer identifier."}},
                        "required": ["id"],
                        "additionalProperties": false
                    }
                }]
            }
        ]
    });
    let (chat_req, shape) = responses_request_to_chat_with_tools(&responses_req).unwrap();
    let unified_resp = convert_openai_tools(chat_req.get("tools")).unwrap();

    // Compile all tools through kiro-lb's canonical OpenAI wire compiler.
    let profile = TargetProfile::openai_chat_function();
    let mut wire_tools = Vec::new();
    for tool in unified_anth.iter().chain(unified_resp.iter()) {
        let (wire, compiled) = unified_tool_to_openai_wire(tool, &profile);
        assert!(
            !compiled.has_blocking_error(),
            "tool '{}' failed compilation: {:?}",
            tool.name,
            compiled.diagnostics
        );
        wire_tools.push(wire.expect("wire tool"));
    }

    (wire_tools, no_arg_source, ticket_source, shape)
}

async fn post_chat(
    client: &reqwest::Client,
    cfg: &LeaselineConfig,
    body: &Value,
) -> reqwest::Response {
    client
        .post(format!("{}/chat/completions", cfg.base_url))
        .bearer_auth(&cfg.api_key)
        .json(body)
        .send()
        .await
        .expect("HTTP request to Leaseline failed")
}

#[tokio::test]
#[ignore = "requires RUN_LIVE_LEASELINE=1 and Leaseline credentials in ~/.config/opencode/opencode.json"]
async fn live_leaseline_deepseek_and_solar_tool_schema_roundtrip() {
    let cfg = load_leaseline_config();

    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(60));
    for ca_path in [
        std::env::var("SSL_CERT_FILE").ok(),
        Some("/etc/ssl/certs/ca-certificates.crt".to_owned()),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(pem) = std::fs::read(&ca_path) {
            if let Ok(certs) = reqwest::Certificate::from_pem_bundle(&pem) {
                for cert in certs {
                    builder = builder.add_root_certificate(cert);
                }
                break;
            }
        }
    }
    let client = builder.build().expect("reqwest client");

    let (wire_tools, no_arg_source, ticket_source, resp_shape) =
        build_anthropic_and_responses_tools();
    let models = [
        "deepseek-v4.1-flash-1017",
        "grok-4.7",
        "solar-pro-4",
        "solar-mini-4.5",
    ];

    for model in models {
        // Case 1: Non-streaming no-arg tool call (C01) + round-trip via chat_completion_to_responses & source validator.
        let req_no_arg = json!({
            "model": model,
            "messages": [
                {"role": "system", "content": "You must call the requested tool immediately with valid JSON arguments and no prose."},
                {"role": "user", "content": "Call get_server_time now."}
            ],
            "tools": wire_tools,
            "tool_choice": {"type": "function", "function": {"name": "get_server_time"}},
            "temperature": 0,
            "stream": false
        });
        let resp = post_chat(&client, &cfg, &req_no_arg).await;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        assert_eq!(
            status.as_u16(),
            200,
            "[{model}] no-arg non-streaming failed ({status}): {body_text}"
        );
        let body: Value = serde_json::from_str(&body_text).expect("valid JSON response");
        let translated = chat_completion_to_responses(&body, model, &resp_shape);
        let fn_call = translated["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call" && item["name"] == "get_server_time")
            .unwrap_or_else(|| {
                panic!("[{model}] expected get_server_time call, got: {translated}")
            });
        let args_str = fn_call["arguments"].as_str().unwrap();
        let args_val: Value = serde_json::from_str(args_str)
            .unwrap_or_else(|e| panic!("[{model}] invalid JSON args '{args_str}': {e}"));
        validate_arguments_against_source(&no_arg_source, &args_val)
            .unwrap_or_else(|e| panic!("[{model}] no-arg validation failed: {e:?}"));
        eprintln!("[LIVE PASS] {model} | no-arg non-streaming | args={args_val}");

        // Case 2: Non-streaming structured Anthropic-origin tool (`create_ticket`).
        let req_ticket = json!({
            "model": model,
            "messages": [
                {"role": "system", "content": "You must call create_ticket immediately."},
                {"role": "user", "content": "Create a high priority ticket titled 'Login timeout' with tags ['auth'] and assignee handle 'alice'."}
            ],
            "tools": wire_tools,
            "tool_choice": {"type": "function", "function": {"name": "create_ticket"}},
            "temperature": 0,
            "stream": false
        });
        let resp = post_chat(&client, &cfg, &req_ticket).await;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        assert_eq!(
            status.as_u16(),
            200,
            "[{model}] create_ticket non-streaming failed ({status}): {body_text}"
        );
        let body: Value = serde_json::from_str(&body_text).expect("valid JSON response");
        let translated = chat_completion_to_responses(&body, model, &resp_shape);
        let fn_call = translated["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call" && item["name"] == "create_ticket")
            .unwrap_or_else(|| panic!("[{model}] expected create_ticket call, got: {translated}"));
        let args_val: Value = serde_json::from_str(fn_call["arguments"].as_str().unwrap()).unwrap();
        validate_arguments_against_source(&ticket_source, &args_val).unwrap_or_else(|e| {
            panic!("[{model}] create_ticket validation failed: {e:?} args={args_val}")
        });
        eprintln!("[LIVE PASS] {model} | create_ticket non-streaming | args={args_val}");

        // Case 3: Streaming Responses-origin namespaced tool (`billing__lookup`) parsed through `stream_responses::translate`!
        let req_stream = json!({
            "model": model,
            "messages": [
                {"role": "system", "content": "You must call billing__lookup immediately."},
                {"role": "user", "content": "Look up billing invoice INV-42."}
            ],
            "tools": wire_tools,
            "tool_choice": {"type": "function", "function": {"name": "billing__lookup"}},
            "temperature": 0,
            "stream": true
        });
        let resp = post_chat(&client, &cfg, &req_stream).await;
        let status = resp.status();
        assert_eq!(
            status.as_u16(),
            200,
            "[{model}] streaming failed ({status})"
        );
        let byte_stream = resp.bytes_stream().map(|res| {
            res.map(|b| String::from_utf8_lossy(&b).into_owned())
                .map_err(|e| StreamError::Upstream(e.to_string()))
        });
        let translated_stream = stream_responses::translate(
            Box::pin(byte_stream),
            model.to_owned(),
            format!("resp_live_{model}"),
            resp_shape.clone(),
        );
        let sse_frames: Vec<String> = translated_stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap_or_else(|e| panic!("[{model}] stream_responses failed: {e}")))
            .collect();
        let completed_data = sse_frames
            .iter()
            .find(|f| f.starts_with("event: response.completed"))
            .and_then(|f| f.lines().find_map(|l| l.strip_prefix("data: ")))
            .unwrap_or_else(|| panic!("[{model}] missing response.completed event"));
        let completed: Value = serde_json::from_str(completed_data).unwrap();
        let fn_call = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap_or_else(|| {
                panic!("[{model}] missing function_call in streamed output: {completed}")
            });
        assert_eq!(
            fn_call["name"], "lookup",
            "[{model}] namespace local name restoration"
        );
        assert_eq!(
            fn_call["namespace"], "billing",
            "[{model}] namespace restoration"
        );
        let args_val: Value = serde_json::from_str(fn_call["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(
            args_val["id"], "INV-42",
            "[{model}] expected INV-42 in {args_val}"
        );
        eprintln!(
            "[LIVE PASS] {model} | namespaced streaming roundtrip | name={} ns={} args={args_val}",
            fn_call["name"], fn_call["namespace"]
        );
    }
}
