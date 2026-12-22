//! Four-layer tool-schema compiler, canonicalizer, diagnostics, and runtime validator.
//!
//! Layers:
//! 1. Semantic source contract (JSON Schema from Anthropic / OpenAI / Responses)
//! 2. Versioned `TargetProfile` (Kiro, OpenAI strict, DeepSeek strict, Anthropic strict, Cohere strict)
//! 3. Wire schema compiler (`compile_tool_schema` / `compile_request_tools`) returning canonical
//!    byte-stable wire schemas, explicit decoders, and structured `Diagnostic` records (zero silent loss)
//! 4. Runtime argument decoder & validator (`CompileResult::decode_arguments` and
//!    `validate_arguments_against_source`)

use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

use crate::convert_core::UnifiedTool;

pub const MAX_SCHEMA_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fidelity {
    Exact,
    Reversible,
    Lossy,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
    Grammar,
    Runtime,
    Descriptive,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decoder {
    #[serde(rename = "identity")]
    Identity,
    #[serde(rename = "null-sentinel-to-missing")]
    NullSentinelToMissing,
    #[serde(rename = "none")]
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub path: String,
    pub code: String,
    pub fidelity: Fidelity,
    pub enforcement: Enforcement,
    pub distinction_lost: bool,
    pub message: String,
    pub action: String,
}

impl Diagnostic {
    pub fn is_blocking(&self) -> bool {
        self.fidelity == Fidelity::Unsupported
            || (self.fidelity == Fidelity::Lossy && self.distinction_lost)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetProfile {
    pub target_id: &'static str,
    pub verified_at: &'static str,
    pub all_properties_required: bool,
    pub requires_closed_objects: bool,
    pub supports_strict_grammar: bool,
    pub drop_empty_required: bool,
    pub allow_empty_object_placeholder: bool,
    pub supports_one_of: bool,
    pub lower_one_of_to_any_of: bool,
    pub supports_all_of: bool,
    pub supports_not: bool,
    pub allow_recursion: bool,
    pub min_required_per_object: usize,
    pub supported_formats: Option<&'static [&'static str]>,
    pub dropped_keywords: &'static [&'static str],
    pub max_min_items: Option<u64>,
    pub max_strict_tools: Option<usize>,
    pub max_aggregate_optional_fields: Option<usize>,
    pub max_aggregate_union_fields: Option<usize>,
    pub max_aggregate_fields: Option<usize>,
    pub max_tool_name_len: usize,
}

const OPENAI_STRICT_FORMATS: &[&str] = &[
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "ipv4",
    "ipv6",
    "uuid",
];

const ANTHROPIC_STRICT_FORMATS: &[&str] = &[
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

const DEEPSEEK_STRICT_FORMATS: &[&str] = &["email", "hostname", "ipv4", "ipv6", "uuid"];

const DEEPSEEK_DROPPED_KEYWORDS: &[&str] = &["minLength", "maxLength", "minItems", "maxItems"];

const ANTHROPIC_DROPPED_KEYWORDS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "maxItems",
];

impl TargetProfile {
    /// Kiro `GenerateAssistantResponse` `toolSpecification.inputSchema.json`.
    pub fn kiro_tool_spec() -> Self {
        Self {
            target_id: "kiro.generate_assistant_response.tool_specification",
            verified_at: "2026-12-22",
            all_properties_required: false,
            requires_closed_objects: false,
            supports_strict_grammar: false,
            drop_empty_required: true,
            allow_empty_object_placeholder: true,
            supports_one_of: true,
            lower_one_of_to_any_of: false,
            supports_all_of: true,
            supports_not: true,
            allow_recursion: true,
            min_required_per_object: 0,
            supported_formats: None,
            dropped_keywords: &[],
            max_min_items: None,
            max_strict_tools: None,
            max_aggregate_optional_fields: None,
            max_aggregate_union_fields: None,
            max_aggregate_fields: None,
            max_tool_name_len: 64,
        }
    }

    /// Standard non-strict OpenAI-compatible chat function tool.
    pub fn openai_chat_function() -> Self {
        Self {
            target_id: "openai.chat.function",
            verified_at: "2026-12-18",
            all_properties_required: false,
            requires_closed_objects: false,
            supports_strict_grammar: false,
            drop_empty_required: false,
            allow_empty_object_placeholder: false,
            supports_one_of: true,
            lower_one_of_to_any_of: false,
            supports_all_of: true,
            supports_not: true,
            allow_recursion: true,
            min_required_per_object: 0,
            supported_formats: None,
            dropped_keywords: &[],
            max_min_items: None,
            max_strict_tools: None,
            max_aggregate_optional_fields: None,
            max_aggregate_union_fields: None,
            max_aggregate_fields: None,
            max_tool_name_len: 64,
        }
    }

    /// OpenAI Chat/Responses strict function tool (`strict: true`).
    pub fn openai_chat_function_strict() -> Self {
        Self {
            target_id: "openai.chat.function.strict",
            verified_at: "2026-12-18",
            all_properties_required: true,
            requires_closed_objects: true,
            supports_strict_grammar: true,
            drop_empty_required: false,
            allow_empty_object_placeholder: false,
            supports_one_of: false,
            lower_one_of_to_any_of: false,
            supports_all_of: false,
            supports_not: false,
            allow_recursion: true,
            min_required_per_object: 0,
            supported_formats: Some(OPENAI_STRICT_FORMATS),
            dropped_keywords: &[],
            max_min_items: None,
            max_strict_tools: None,
            max_aggregate_optional_fields: None,
            max_aggregate_union_fields: None,
            max_aggregate_fields: None,
            max_tool_name_len: 64,
        }
    }

    /// DeepSeek strict beta chat function tool.
    pub fn deepseek_chat_function_strict() -> Self {
        Self {
            target_id: "deepseek.beta.chat.function.strict",
            verified_at: "2026-12-18",
            all_properties_required: true,
            requires_closed_objects: true,
            supports_strict_grammar: true,
            drop_empty_required: false,
            allow_empty_object_placeholder: false,
            supports_one_of: false,
            lower_one_of_to_any_of: false,
            supports_all_of: false,
            supports_not: false,
            allow_recursion: true,
            min_required_per_object: 0,
            supported_formats: Some(DEEPSEEK_STRICT_FORMATS),
            dropped_keywords: DEEPSEEK_DROPPED_KEYWORDS,
            max_min_items: None,
            max_strict_tools: None,
            max_aggregate_optional_fields: None,
            max_aggregate_union_fields: None,
            max_aggregate_fields: None,
            max_tool_name_len: 128,
        }
    }

    /// Anthropic Messages raw strict tool (`strict: true`).
    pub fn anthropic_messages_tool_strict() -> Self {
        Self {
            target_id: "anthropic.messages.tool.strict.raw",
            verified_at: "2026-12-18",
            all_properties_required: false,
            requires_closed_objects: true,
            supports_strict_grammar: true,
            drop_empty_required: false,
            allow_empty_object_placeholder: false,
            supports_one_of: false,
            lower_one_of_to_any_of: true,
            supports_all_of: false,
            supports_not: false,
            allow_recursion: false,
            min_required_per_object: 0,
            supported_formats: Some(ANTHROPIC_STRICT_FORMATS),
            dropped_keywords: ANTHROPIC_DROPPED_KEYWORDS,
            max_min_items: Some(1),
            max_strict_tools: Some(20),
            max_aggregate_optional_fields: Some(24),
            max_aggregate_union_fields: Some(16),
            max_aggregate_fields: None,
            max_tool_name_len: 64,
        }
    }

    /// Cohere V2 `strict_tools=True`.
    pub fn cohere_v2_strict() -> Self {
        Self {
            target_id: "cohere.v2.chat.strict_tools",
            verified_at: "2026-12-18",
            all_properties_required: false,
            requires_closed_objects: false,
            supports_strict_grammar: true,
            drop_empty_required: false,
            allow_empty_object_placeholder: false,
            supports_one_of: false,
            lower_one_of_to_any_of: false,
            supports_all_of: false,
            supports_not: false,
            allow_recursion: true,
            min_required_per_object: 1,
            supported_formats: Some(&["date-time", "email", "ipv4", "uuid"]),
            dropped_keywords: ANTHROPIC_DROPPED_KEYWORDS,
            max_min_items: None,
            max_strict_tools: None,
            max_aggregate_optional_fields: None,
            max_aggregate_union_fields: None,
            max_aggregate_fields: Some(200),
            max_tool_name_len: 64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompileResult {
    pub target_id: String,
    pub wire_schema: Option<Value>,
    pub decoder: Decoder,
    pub null_sentinel_paths: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_schema: Option<Value>,
    pub diagnostics: Vec<Diagnostic>,
}

impl CompileResult {
    pub fn has_blocking_error(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_blocking)
    }

    pub fn overall_fidelity(&self) -> Fidelity {
        let mut worst = Fidelity::Exact;
        for d in &self.diagnostics {
            worst = match (worst, d.fidelity) {
                (Fidelity::Unsupported, _) | (_, Fidelity::Unsupported) => Fidelity::Unsupported,
                (Fidelity::Lossy, _) | (_, Fidelity::Lossy) => Fidelity::Lossy,
                (Fidelity::Reversible, _) | (_, Fidelity::Reversible) => Fidelity::Reversible,
                _ => Fidelity::Exact,
            };
        }
        worst
    }

    /// Applies the declared decoder to model-returned arguments.
    /// For `Decoder::NullSentinelToMissing`, performs schema-guided traversal against
    /// the semantic source schema (resolving `$ref` and selecting active union branches)
    /// so only optional non-nullable properties decode `null` -> missing while required
    /// nullable properties keep explicit `null` and `$defs` optional fields never corrupt
    /// unrelated root properties.
    pub fn decode_arguments(&self, args: &Value) -> Value {
        if self.decoder != Decoder::NullSentinelToMissing {
            return args.clone();
        }
        let mut out = args.clone();
        if let Some(ref source) = self.source_schema {
            decode_with_source_schema(source, source, &mut out, 0);
        }
        out
    }
}

fn decode_with_source_schema(root: &Value, schema: &Value, value: &mut Value, depth: usize) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    let Some(map) = schema.as_object() else {
        return;
    };

    // Follow local `$ref` first, then continue with Draft 2020-12 sibling keywords.
    if let Some(r) = map.get("$ref").and_then(Value::as_str) {
        if !is_external_uri(r) {
            if let Some(target) = lookup_ref(root, r) {
                decode_with_source_schema(root, target, value, depth + 1);
            }
        }
    }

    // Apply `allOf` subschemas sequentially.
    if let Some(Value::Array(branches)) = map.get("allOf") {
        for b in branches {
            decode_with_source_schema(root, b, value, depth + 1);
        }
    }

    // For `anyOf` / `oneOf`, decode against the active branch whose decoded value validates.
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(branches)) = map.get(key) {
            let mut matched_candidate: Option<Value> = None;
            let mut match_count = 0usize;
            for b in branches {
                let mut candidate = value.clone();
                decode_with_source_schema(root, b, &mut candidate, depth + 1);
                let mut errs = Vec::new();
                validate_node(root, b, &candidate, "$", depth + 1, &mut errs);
                if errs.is_empty() {
                    match_count += 1;
                    if matched_candidate.is_none() {
                        matched_candidate = Some(candidate);
                    }
                    if key == "anyOf" {
                        break;
                    }
                }
            }
            if let Some(candidate) = matched_candidate {
                if key == "anyOf" || match_count == 1 {
                    *value = candidate;
                }
            }
        }
    }

    if let Value::Array(items) = value {
        if let Some(Value::Array(prefix)) = map.get("prefixItems") {
            for (i, item) in items.iter_mut().enumerate() {
                if let Some(ps) = prefix.get(i) {
                    decode_with_source_schema(root, ps, item, depth + 1);
                } else if let Some(rest_schema) = map.get("items").filter(|s| s.is_object()) {
                    decode_with_source_schema(root, rest_schema, item, depth + 1);
                }
            }
        } else if let Some(item_schema) = map.get("items") {
            match item_schema {
                Value::Array(tuple) => {
                    for (i, item) in items.iter_mut().enumerate() {
                        if let Some(ts) = tuple.get(i) {
                            decode_with_source_schema(root, ts, item, depth + 1);
                        } else if let Some(addl) =
                            map.get("additionalItems").filter(|s| s.is_object())
                        {
                            decode_with_source_schema(root, addl, item, depth + 1);
                        }
                    }
                }
                Value::Object(_) => {
                    for item in items.iter_mut() {
                        decode_with_source_schema(root, item_schema, item, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    if let Value::Object(obj) = value {
        let required: HashSet<&str> = map
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let props = map.get("properties").and_then(Value::as_object);
        let keys: Vec<String> = obj.keys().cloned().collect();
        for k in keys {
            if let Some(prop_schema) = props.and_then(|p| p.get(&k)) {
                let is_optional = !required.contains(k.as_str());
                if is_optional && obj.get(&k).is_some_and(Value::is_null) {
                    let mut ref_seen = HashSet::new();
                    if !schema_allows_null(prop_schema, root, &mut ref_seen) {
                        obj.remove(&k);
                        continue;
                    }
                }
                if let Some(child) = obj.get_mut(&k) {
                    decode_with_source_schema(root, prop_schema, child, depth + 1);
                }
            } else if let Some(ap) = map.get("additionalProperties").filter(|v| v.is_object()) {
                if let Some(child) = obj.get_mut(&k) {
                    decode_with_source_schema(root, ap, child, depth + 1);
                }
            }
        }
    }
}

/// Recursively sorts all JSON object keys lexicographically so semantically
/// equivalent schemas produce byte-identical JSON for prompt-cache stability.
pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut out = Map::with_capacity(map.len());
            for (k, v) in sorted {
                out.insert(k.clone(), canonicalize_json(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

pub fn canonical_json_string(value: &Value) -> String {
    serde_json::to_string(&canonicalize_json(value)).unwrap_or_default()
}

fn is_external_uri(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || (!lower.is_empty() && !lower.starts_with('#'))
}

fn lookup_ref<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    let ptr = pointer.strip_prefix('#')?;
    if ptr.is_empty() {
        return Some(root);
    }
    root.pointer(ptr)
}

fn schema_allows_null(node: &Value, root: &Value, seen_refs: &mut HashSet<String>) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    if let Some(t) = obj.get("type") {
        match t {
            Value::String(s) if s == "null" => return true,
            Value::Array(arr) if arr.iter().any(|v| v.as_str() == Some("null")) => return true,
            _ => {}
        }
    }
    if obj.get("nullable") == Some(&Value::Bool(true)) {
        return true;
    }
    if let Some(Value::Array(en)) = obj.get("enum") {
        if en.iter().any(Value::is_null) {
            return true;
        }
    }
    if obj.get("const").is_some_and(Value::is_null) {
        return true;
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = obj.get(key) {
            if branches
                .iter()
                .any(|b| schema_allows_null(b, root, seen_refs))
            {
                return true;
            }
        }
    }
    if let Some(r) = obj.get("$ref").and_then(Value::as_str) {
        if seen_refs.insert(r.to_owned()) {
            let allows = lookup_ref(root, r)
                .is_some_and(|target| schema_allows_null(target, root, seen_refs));
            seen_refs.remove(r);
            return allows;
        }
    }
    false
}

fn make_nullable(schema: Value) -> Value {
    let Value::Object(mut obj) = schema else {
        return serde_json::json!({"anyOf": [schema, {"type": "null"}]});
    };
    let complex_or_ref = obj.contains_key("$ref")
        || obj.contains_key("anyOf")
        || obj.contains_key("oneOf")
        || obj.contains_key("allOf")
        || obj.contains_key("const");
    if complex_or_ref {
        return serde_json::json!({"anyOf": [Value::Object(obj), {"type": "null"}]});
    }
    match obj.get("type").cloned() {
        Some(Value::String(t)) if t != "null" => {
            obj.insert(
                "type".into(),
                Value::Array(vec![Value::String(t), Value::String("null".into())]),
            );
            if let Some(Value::Array(en)) = obj.get_mut("enum") {
                if !en.iter().any(Value::is_null) {
                    en.push(Value::Null);
                }
            }
            Value::Object(obj)
        }
        Some(Value::Array(mut arr)) => {
            if !arr.iter().any(|v| v.as_str() == Some("null")) {
                arr.push(Value::String("null".into()));
            }
            obj.insert("type".into(), Value::Array(arr));
            if let Some(Value::Array(en)) = obj.get_mut("enum") {
                if !en.iter().any(Value::is_null) {
                    en.push(Value::Null);
                }
            }
            Value::Object(obj)
        }
        Some(Value::String(_)) => Value::Object(obj),
        _ => serde_json::json!({"anyOf": [Value::Object(obj), {"type": "null"}]}),
    }
}

fn is_object_schema(obj: &Map<String, Value>) -> bool {
    if obj.contains_key("properties") {
        return true;
    }
    match obj.get("type") {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("object")),
        _ => false,
    }
}

struct CompileCtx<'a> {
    tool_name: &'a str,
    root: &'a Value,
    profile: &'a TargetProfile,
    diagnostics: Vec<Diagnostic>,
    null_sentinel_paths: Vec<Vec<String>>,
    used_null_sentinel: bool,
    active_refs: HashSet<String>,
}

impl<'a> CompileCtx<'a> {
    fn push(&mut self, diag: Diagnostic) {
        self.diagnostics.push(diag);
    }

    fn compile_node(
        &mut self,
        node: &Value,
        path: &str,
        arg_path: &[String],
        depth: usize,
        is_root: bool,
    ) -> Value {
        if depth > MAX_SCHEMA_DEPTH {
            self.push(Diagnostic {
                path: path.to_owned(),
                code: "SCHEMA_DEPTH_EXCEEDED".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Schema nesting depth exceeds maximum bound of {MAX_SCHEMA_DEPTH}"
                ),
                action: "reject".into(),
            });
            return Value::Object(Map::new());
        }
        if let Some(b) = node.as_bool() {
            if !is_root && !self.profile.supports_strict_grammar {
                let lowered = if b {
                    Value::Object(Map::new())
                } else {
                    serde_json::json!({"not": {}})
                };
                self.push(Diagnostic {
                    path: path.to_owned(),
                    code: "BOOLEAN_SCHEMA_LOWERED".into(),
                    fidelity: Fidelity::Exact,
                    enforcement: Enforcement::Descriptive,
                    distinction_lost: false,
                    message: format!(
                        "Lowered boolean schema `{b}` to equivalent object schema for target '{}'",
                        self.profile.target_id
                    ),
                    action: "lowered_boolean_schema".into(),
                });
                return lowered;
            }
            self.push(Diagnostic {
                path: path.to_owned(),
                code: "BARE_BOOLEAN_SCHEMA".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message:
                    "Bare boolean JSON Schema (true/false) is not allowed for strict tool schemas"
                        .into(),
                action: "reject".into(),
            });
            return Value::Object(Map::new());
        }
        let Some(map) = node.as_object() else {
            self.push(Diagnostic {
                path: path.to_owned(),
                code: "INVALID_SCHEMA_NODE".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: "Tool schema node must be a JSON object".into(),
                action: "reject".into(),
            });
            return Value::Object(Map::new());
        };

        if is_root {
            if map.contains_key("anyOf") || map.contains_key("oneOf") {
                self.push(Diagnostic {
                    path: path.to_owned(),
                    code: "ROOT_MUST_BE_OBJECT".into(),
                    fidelity: Fidelity::Unsupported,
                    enforcement: Enforcement::None,
                    distinction_lost: true,
                    message: format!(
                        "Tool '{}' root schema cannot be a top-level union (anyOf/oneOf); root must be an object",
                        self.tool_name
                    ),
                    action: "reject".into(),
                });
            }
            if let Some(t) = map.get("type") {
                if t.as_str() != Some("object") {
                    self.push(Diagnostic {
                        path: path.to_owned(),
                        code: "ROOT_MUST_BE_OBJECT".into(),
                        fidelity: Fidelity::Unsupported,
                        enforcement: Enforcement::None,
                        distinction_lost: true,
                        message: format!(
                            "Tool '{}' root schema must have type \"object\", got {t}",
                            self.tool_name
                        ),
                        action: "reject".into(),
                    });
                }
            }
        }

        // Security check: reject external $ref URIs (C19, C33).
        // Note: `$id` is a schema identifier URI (e.g. `https://example.com/schema.json`),
        // not a network fetch target, so `$id` must never be blocked.
        if let Some(uri) = map.get("$ref").and_then(Value::as_str) {
            if is_external_uri(uri) {
                self.push(Diagnostic {
                    path: format!("{path}.$ref"),
                    code: "EXTERNAL_REF_FORBIDDEN".into(),
                    fidelity: Fidelity::Unsupported,
                    enforcement: Enforcement::None,
                    distinction_lost: true,
                    message: format!(
                        "External URI in $ref ('{uri}') is forbidden; inline schemas locally"
                    ),
                    action: "reject".into(),
                });
            } else if !self.profile.allow_recursion {
                // Check recursion by walking target through active_refs.
                if self.active_refs.contains(uri) {
                    self.push(Diagnostic {
                        path: format!("{path}.$ref"),
                        code: "RECURSIVE_REF_UNSUPPORTED".into(),
                        fidelity: Fidelity::Unsupported,
                        enforcement: Enforcement::None,
                        distinction_lost: true,
                        message: format!(
                            "Recursive $ref '{uri}' is not supported by target '{}'",
                            self.profile.target_id
                        ),
                        action: "reject".into(),
                    });
                } else if let Some(target) = lookup_ref(self.root, uri) {
                    self.active_refs.insert(uri.to_owned());
                    let mut cycle_seen = self.active_refs.clone();
                    if contains_cycle(target, self.root, &mut cycle_seen, 0) {
                        self.push(Diagnostic {
                            path: format!("{path}.$ref"),
                            code: "RECURSIVE_REF_UNSUPPORTED".into(),
                            fidelity: Fidelity::Unsupported,
                            enforcement: Enforcement::None,
                            distinction_lost: true,
                            message: format!(
                                "Recursive $ref '{uri}' is not supported by target '{}'",
                                self.profile.target_id
                            ),
                            action: "reject".into(),
                        });
                    }
                    self.active_refs.remove(uri);
                }
            }
        }

        let mut out = Map::new();

        // Check unsupported composition keywords.
        if map.contains_key("allOf") && !self.profile.supports_all_of {
            self.push(Diagnostic {
                path: format!("{path}.allOf"),
                code: "UNSUPPORTED_KEYWORD".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Keyword 'allOf' is unsupported on target '{}'",
                    self.profile.target_id
                ),
                action: "reject".into(),
            });
        }
        if map.contains_key("not") && !self.profile.supports_not {
            self.push(Diagnostic {
                path: format!("{path}.not"),
                code: "UNSUPPORTED_KEYWORD".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Keyword 'not' is unsupported on target '{}'",
                    self.profile.target_id
                ),
                action: "reject".into(),
            });
        }
        if map.contains_key("oneOf")
            && !self.profile.supports_one_of
            && !self.profile.lower_one_of_to_any_of
        {
            self.push(Diagnostic {
                path: format!("{path}.oneOf"),
                code: "UNSUPPORTED_KEYWORD".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Keyword 'oneOf' is unsupported on target '{}'",
                    self.profile.target_id
                ),
                action: "reject".into(),
            });
        }

        // First collect source `required` entries (deduplicated, preserving order).
        let mut source_required: Vec<String> = Vec::new();
        let mut req_seen: HashSet<String> = HashSet::new();
        let has_required_key = map.contains_key("required");
        if let Some(Value::Array(req_arr)) = map.get("required") {
            for item in req_arr {
                if let Some(name) = item.as_str() {
                    if req_seen.insert(name.to_owned()) {
                        source_required.push(name.to_owned());
                    } else {
                        self.push(Diagnostic {
                            path: format!("{path}.required"),
                            code: "DUPLICATE_REQUIRED_REMOVED".into(),
                            fidelity: Fidelity::Exact,
                            enforcement: Enforcement::None,
                            distinction_lost: false,
                            message: format!(
                                "Removed duplicate entry '{name}' from required array"
                            ),
                            action: "deduplicated".into(),
                        });
                    }
                }
            }
        }

        // Check for required keys missing from declared properties.
        if let Some(Value::Object(props)) = map.get("properties") {
            for req in &source_required {
                if !props.contains_key(req) {
                    self.push(Diagnostic {
                        path: format!("{path}.required.{req}"),
                        code: "UNKNOWN_REQUIRED_PROPERTY".into(),
                        fidelity: Fidelity::Lossy,
                        enforcement: Enforcement::Runtime,
                        distinction_lost: false,
                        message: format!("Required property '{req}' is not declared in properties"),
                        action: "warn".into(),
                    });
                }
            }
        }

        let mut wire_required = source_required.clone();

        // Process every key in deterministic sorted order.
        let sorted_keys: BTreeMap<&String, &Value> = map.iter().collect();
        for (k, v) in sorted_keys {
            // Dropped constraint keywords for this target.
            if self.profile.dropped_keywords.contains(&k.as_str()) {
                self.push(Diagnostic {
                    path: format!("{path}.{k}"),
                    code: "KEYWORD_DROPPED_FOR_TARGET".into(),
                    fidelity: Fidelity::Lossy,
                    enforcement: Enforcement::Runtime,
                    distinction_lost: false,
                    message: format!(
                        "Keyword '{k}' is not enforced by '{}' and was dropped; enforce in runtime validator",
                        self.profile.target_id
                    ),
                    action: "drop_and_validate_at_runtime".into(),
                });
                continue;
            }
            if k == "minItems" {
                if let (Some(max_allowed), Some(val)) = (self.profile.max_min_items, v.as_u64()) {
                    if val > max_allowed {
                        self.push(Diagnostic {
                            path: format!("{path}.minItems"),
                            code: "KEYWORD_DROPPED_FOR_TARGET".into(),
                            fidelity: Fidelity::Lossy,
                            enforcement: Enforcement::Runtime,
                            distinction_lost: false,
                            message: format!(
                                "Keyword 'minItems={val}' exceeds target '{}' limit ({max_allowed}) and was dropped; enforce in runtime validator",
                                self.profile.target_id
                            ),
                            action: "drop_and_validate_at_runtime".into(),
                        });
                        continue;
                    }
                }
            }
            if k == "format" {
                if let (Some(allowlist), Some(fmt)) = (self.profile.supported_formats, v.as_str()) {
                    if !allowlist.contains(&fmt) {
                        self.push(Diagnostic {
                            path: format!("{path}.format"),
                            code: "UNSUPPORTED_FORMAT_DROPPED".into(),
                            fidelity: Fidelity::Lossy,
                            enforcement: Enforcement::Runtime,
                            distinction_lost: false,
                            message: format!(
                                "Format '{fmt}' is not in target '{}' allowlist and was dropped; enforce in runtime validator",
                                self.profile.target_id
                            ),
                            action: "drop_and_validate_at_runtime".into(),
                        });
                        continue;
                    }
                }
            }
            if k == "required" {
                // Emitted after processing properties so all-properties-required can add entries.
                continue;
            }
            if k == "additionalProperties" {
                match v {
                    Value::Bool(false) => {
                        out.insert(k.clone(), Value::Bool(false));
                    }
                    Value::Bool(true) | Value::Object(_) => {
                        if self.profile.requires_closed_objects {
                            self.push(Diagnostic {
                                path: format!("{path}.additionalProperties"),
                                code: "OPEN_OBJECT_UNSUPPORTED".into(),
                                fidelity: Fidelity::Unsupported,
                                enforcement: Enforcement::None,
                                distinction_lost: true,
                                message: format!(
                                    "Intentionally open object (additionalProperties != false) cannot be preserved by strict target '{}'",
                                    self.profile.target_id
                                ),
                                action: "reject".into(),
                            });
                        } else if v.is_object() {
                            let compiled = self.compile_node(
                                v,
                                &format!("{path}.additionalProperties"),
                                arg_path,
                                depth + 1,
                                false,
                            );
                            out.insert(k.clone(), compiled);
                        } else {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    other => {
                        out.insert(k.clone(), other.clone());
                    }
                }
                continue;
            }
            if k == "properties" {
                if let Value::Object(props) = v {
                    let sorted_props: BTreeMap<&String, &Value> = props.iter().collect();
                    let mut compiled_props = Map::with_capacity(props.len());
                    for (pn, pv) in sorted_props {
                        let prop_path = format!("{path}.properties.{pn}");
                        let mut next_arg_path = arg_path.to_vec();
                        next_arg_path.push(pn.clone());
                        let mut compiled_prop =
                            self.compile_node(pv, &prop_path, &next_arg_path, depth + 1, false);
                        if self.profile.all_properties_required && !req_seen.contains(pn) {
                            let mut ref_seen = HashSet::new();
                            if schema_allows_null(pv, self.root, &mut ref_seen) {
                                self.push(Diagnostic {
                                    path: prop_path,
                                    code: "OPTIONAL_NULLABLE_STATE_COLLAPSE".into(),
                                    fidelity: Fidelity::Lossy,
                                    enforcement: Enforcement::None,
                                    distinction_lost: true,
                                    message: format!(
                                        "Optional nullable property '{pn}' collapses missing and explicit null states on all-properties-required target '{}'",
                                        self.profile.target_id
                                    ),
                                    action: "reject".into(),
                                });
                            } else {
                                compiled_prop = canonicalize_json(&make_nullable(compiled_prop));
                                wire_required.push(pn.clone());
                                req_seen.insert(pn.clone());
                                self.used_null_sentinel = true;
                                self.null_sentinel_paths.push(next_arg_path);
                                self.push(Diagnostic {
                                    path: prop_path,
                                    code: "OPTIONAL_ENCODED_AS_NULL_SENTINEL".into(),
                                    fidelity: Fidelity::Reversible,
                                    enforcement: Enforcement::Grammar,
                                    distinction_lost: false,
                                    message: format!(
                                        "Optional non-nullable property '{pn}' encoded as required nullable for '{}' with null-sentinel-to-missing decoder",
                                        self.profile.target_id
                                    ),
                                    action: "decode_null_to_missing".into(),
                                });
                            }
                        }
                        compiled_props.insert(pn.clone(), compiled_prop);
                    }
                    out.insert(k.clone(), Value::Object(compiled_props));
                    continue;
                }
            }
            if k == "items" {
                if let Value::Array(tuple_items) = v {
                    if self.profile.supports_strict_grammar {
                        self.push(Diagnostic {
                            path: format!("{path}.items"),
                            code: "TUPLE_ITEMS_UNSUPPORTED".into(),
                            fidelity: Fidelity::Unsupported,
                            enforcement: Enforcement::None,
                            distinction_lost: true,
                            message: format!(
                                "Tuple array 'items: [...]' is not supported by strict target '{}'",
                                self.profile.target_id
                            ),
                            action: "reject".into(),
                        });
                    } else {
                        let compiled_tuple: Vec<Value> = tuple_items
                            .iter()
                            .enumerate()
                            .map(|(i, item)| {
                                let mut next_arg_path = arg_path.to_vec();
                                next_arg_path.push(i.to_string());
                                self.compile_node(
                                    item,
                                    &format!("{path}.items[{i}]"),
                                    &next_arg_path,
                                    depth + 1,
                                    false,
                                )
                            })
                            .collect();
                        self.push(Diagnostic {
                            path: format!("{path}.items"),
                            code: "TUPLE_ITEMS_FORWARDED".into(),
                            fidelity: Fidelity::Lossy,
                            enforcement: Enforcement::Descriptive,
                            distinction_lost: false,
                            message: format!(
                                "Forwarded Draft-07 tuple 'items: [...]' to non-strict target '{}'",
                                self.profile.target_id
                            ),
                            action: "forwarded_tuple_items".into(),
                        });
                        out.insert(k.clone(), Value::Array(compiled_tuple));
                    }
                    continue;
                }
                let mut next_arg_path = arg_path.to_vec();
                next_arg_path.push("*".into());
                let compiled = self.compile_node(
                    v,
                    &format!("{path}.items"),
                    &next_arg_path,
                    depth + 1,
                    false,
                );
                out.insert(k.clone(), compiled);
                continue;
            }
            if k == "oneOf" && self.profile.lower_one_of_to_any_of {
                if let Value::Array(branches) = v {
                    let compiled_branches: Vec<Value> = branches
                        .iter()
                        .enumerate()
                        .map(|(i, b)| {
                            self.compile_node(
                                b,
                                &format!("{path}.oneOf[{i}]"),
                                arg_path,
                                depth + 1,
                                false,
                            )
                        })
                        .collect();
                    self.push(Diagnostic {
                        path: format!("{path}.oneOf"),
                        code: "ONE_OF_LOWERED_TO_ANY_OF".into(),
                        fidelity: Fidelity::Lossy,
                        enforcement: Enforcement::Runtime,
                        distinction_lost: false,
                        message: format!(
                            "Lowered 'oneOf' to 'anyOf' for target '{}'; exclusivity must be validated at runtime",
                            self.profile.target_id
                        ),
                        action: "lower_and_validate_at_runtime".into(),
                    });
                    if let Some(Value::Array(existing)) = out.get_mut("anyOf") {
                        existing.extend(compiled_branches);
                    } else {
                        out.insert("anyOf".into(), Value::Array(compiled_branches));
                    }
                    continue;
                }
            }
            if matches!(k.as_str(), "anyOf" | "oneOf" | "allOf") {
                if let Value::Array(branches) = v {
                    let compiled_branches: Vec<Value> = branches
                        .iter()
                        .enumerate()
                        .map(|(i, b)| {
                            self.compile_node(
                                b,
                                &format!("{path}.{k}[{i}]"),
                                arg_path,
                                depth + 1,
                                false,
                            )
                        })
                        .collect();
                    out.insert(k.clone(), Value::Array(compiled_branches));
                    continue;
                }
            }
            if matches!(k.as_str(), "$defs" | "definitions") {
                if let Value::Object(defs) = v {
                    let sorted_defs: BTreeMap<&String, &Value> = defs.iter().collect();
                    let mut compiled_defs = Map::with_capacity(defs.len());
                    for (dn, dv) in sorted_defs {
                        let def_arg_path = vec![k.clone(), dn.clone()];
                        let compiled_def = self.compile_node(
                            dv,
                            &format!("{path}.{k}.{dn}"),
                            &def_arg_path,
                            depth + 1,
                            false,
                        );
                        compiled_defs.insert(dn.clone(), compiled_def);
                    }
                    out.insert(k.clone(), Value::Object(compiled_defs));
                    continue;
                }
            }
            // Data-valued JSON Schema keywords must be copied verbatim (canonicalized)
            // and NEVER recursively compiled as JSON Schemas.
            if matches!(k.as_str(), "default" | "const" | "enum" | "examples") {
                out.insert(k.clone(), canonicalize_json(v));
                continue;
            }
            if v.is_object() {
                out.insert(
                    k.clone(),
                    self.compile_node(v, &format!("{path}.{k}"), arg_path, depth + 1, false),
                );
            } else if let Value::Array(items) = v {
                out.insert(
                    k.clone(),
                    Value::Array(
                        items
                            .iter()
                            .enumerate()
                            .map(|(i, item)| {
                                if item.is_object() {
                                    self.compile_node(
                                        item,
                                        &format!("{path}.{k}[{i}]"),
                                        arg_path,
                                        depth + 1,
                                        false,
                                    )
                                } else {
                                    item.clone()
                                }
                            })
                            .collect(),
                    ),
                );
            } else {
                out.insert(k.clone(), v.clone());
            }
        }

        // Object-level post-processing: closed object enforcement, required array, min-required check.
        if is_object_schema(map) {
            if self.profile.requires_closed_objects && !map.contains_key("additionalProperties") {
                out.insert("additionalProperties".into(), Value::Bool(false));
                self.push(Diagnostic {
                    path: format!("{path}.additionalProperties"),
                    code: "IMPLICIT_ADDITIONAL_PROPERTIES_CLOSED".into(),
                    fidelity: Fidelity::Lossy,
                    enforcement: Enforcement::Grammar,
                    distinction_lost: false,
                    message: format!(
                        "Injected additionalProperties: false for strict target '{}'",
                        self.profile.target_id
                    ),
                    action: "closed_object".into(),
                });
            }
            if self.profile.all_properties_required && !out.contains_key("properties") {
                out.insert("properties".into(), Value::Object(Map::new()));
            }
            if self.profile.min_required_per_object > 0
                && wire_required.len() < self.profile.min_required_per_object
            {
                self.push(Diagnostic {
                    path: format!("{path}.required"),
                    code: "MIN_REQUIRED_NOT_MET".into(),
                    fidelity: Fidelity::Unsupported,
                    enforcement: Enforcement::None,
                    distinction_lost: true,
                    message: format!(
                        "Target '{}' requires at least {} required property per object (found {})",
                        self.profile.target_id,
                        self.profile.min_required_per_object,
                        wire_required.len()
                    ),
                    action: "reject".into(),
                });
            }
        }

        // Emit `required` according to target policy.
        if wire_required.is_empty() {
            if has_required_key && self.profile.drop_empty_required {
                self.push(Diagnostic {
                    path: format!("{path}.required"),
                    code: "EMPTY_REQUIRED_OMITTED".into(),
                    fidelity: Fidelity::Exact,
                    enforcement: Enforcement::None,
                    distinction_lost: false,
                    message: format!(
                        "Omitted empty required: [] array for target '{}'",
                        self.profile.target_id
                    ),
                    action: "omitted_empty_required".into(),
                });
            } else if has_required_key
                || (is_object_schema(map) && self.profile.all_properties_required)
            {
                out.insert("required".into(), Value::Array(Vec::new()));
            }
        } else {
            out.insert(
                "required".into(),
                Value::Array(wire_required.into_iter().map(Value::String).collect()),
            );
        }

        canonicalize_json(&Value::Object(out))
    }
}

fn contains_cycle(node: &Value, root: &Value, seen: &mut HashSet<String>, depth: usize) -> bool {
    if depth > MAX_SCHEMA_DEPTH {
        return true;
    }
    match node {
        Value::Object(map) => {
            if let Some(r) = map.get("$ref").and_then(Value::as_str) {
                if seen.contains(r) {
                    return true;
                }
                if let Some(target) = lookup_ref(root, r) {
                    seen.insert(r.to_owned());
                    let cyclic = contains_cycle(target, root, seen, depth + 1);
                    seen.remove(r);
                    if cyclic {
                        return true;
                    }
                }
            }
            for (k, v) in map {
                if k == "$defs" || k == "definitions" {
                    continue;
                }
                if contains_cycle(v, root, seen, depth + 1) {
                    return true;
                }
            }
            false
        }
        Value::Array(items) => items
            .iter()
            .any(|i| contains_cycle(i, root, seen, depth + 1)),
        _ => false,
    }
}

/// Compile one tool's semantic input schema for a pinned `TargetProfile`.
pub fn compile_tool_schema(
    tool_name: &str,
    schema: Option<&Value>,
    source_strict: Option<bool>,
    profile: &TargetProfile,
) -> CompileResult {
    let mut diagnostics = Vec::new();
    if source_strict == Some(true) && !profile.supports_strict_grammar {
        diagnostics.push(Diagnostic {
            path: format!("tools.{tool_name}.strict"),
            code: "STRICT_MODE_NOT_ENFORCED".into(),
            fidelity: Fidelity::Lossy,
            enforcement: Enforcement::None,
            distinction_lost: false,
            message: format!(
                "Tool '{tool_name}' requested strict=true, but target '{}' does not enforce constrained grammar decoding and does not validate tool arguments at runtime; client must validate arguments",
                profile.target_id
            ),
            action: "client_must_validate_at_runtime".into(),
        });
    }

    let empty_default;
    let effective = match schema {
        None | Some(Value::Null) => {
            if profile.allow_empty_object_placeholder {
                return CompileResult {
                    target_id: profile.target_id.to_owned(),
                    wire_schema: Some(Value::Object(Map::new())),
                    decoder: Decoder::Identity,
                    null_sentinel_paths: Vec::new(),
                    source_schema: None,
                    diagnostics,
                };
            }
            empty_default = serde_json::json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            });
            &empty_default
        }
        Some(Value::Object(m)) if m.is_empty() && profile.allow_empty_object_placeholder => {
            return CompileResult {
                target_id: profile.target_id.to_owned(),
                wire_schema: Some(Value::Object(Map::new())),
                decoder: Decoder::Identity,
                null_sentinel_paths: Vec::new(),
                source_schema: Some(Value::Object(Map::new())),
                diagnostics,
            };
        }
        Some(v) => v,
    };

    let mut ctx = CompileCtx {
        tool_name,
        root: effective,
        profile,
        diagnostics,
        null_sentinel_paths: Vec::new(),
        used_null_sentinel: false,
        active_refs: HashSet::new(),
    };
    let compiled = ctx.compile_node(
        effective,
        &format!("tools.{tool_name}.input_schema"),
        &[],
        0,
        true,
    );
    let blocking = ctx.diagnostics.iter().any(Diagnostic::is_blocking);
    if blocking {
        CompileResult {
            target_id: profile.target_id.to_owned(),
            wire_schema: None,
            decoder: Decoder::None,
            null_sentinel_paths: Vec::new(),
            source_schema: Some(effective.clone()),
            diagnostics: ctx.diagnostics,
        }
    } else {
        CompileResult {
            target_id: profile.target_id.to_owned(),
            wire_schema: Some(compiled),
            decoder: if ctx.used_null_sentinel {
                Decoder::NullSentinelToMissing
            } else {
                Decoder::Identity
            },
            null_sentinel_paths: ctx.null_sentinel_paths,
            source_schema: Some(effective.clone()),
            diagnostics: ctx.diagnostics,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct SchemaCounts {
    total_fields: usize,
    optional_fields: usize,
    union_fields: usize,
}

fn count_schema_metrics(node: &Value, depth: usize, out: &mut SchemaCounts) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    let Some(map) = node.as_object() else {
        return;
    };
    let required: HashSet<&str> = map
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if let Some(Value::Object(props)) = map.get("properties") {
        for (name, prop) in props {
            out.total_fields += 1;
            if !required.contains(name.as_str()) {
                out.optional_fields += 1;
            }
            if is_union_schema(prop) {
                out.union_fields += 1;
            }
            count_schema_metrics(prop, depth + 1, out);
        }
    }
    if let Some(items) = map.get("items") {
        count_schema_metrics(items, depth + 1, out);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(branches)) = map.get(key) {
            for b in branches {
                count_schema_metrics(b, depth + 1, out);
            }
        }
    }
}

fn is_union_schema(node: &Value) -> bool {
    let Some(map) = node.as_object() else {
        return false;
    };
    if map.contains_key("anyOf") || map.contains_key("oneOf") {
        return true;
    }
    matches!(map.get("type"), Some(Value::Array(a)) if a.len() > 1)
}

#[derive(Clone, Debug)]
pub struct RequestCompileResult {
    pub target_id: String,
    pub tools: Vec<(String, CompileResult)>,
    pub diagnostics: Vec<Diagnostic>,
}

impl RequestCompileResult {
    pub fn has_blocking_error(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_blocking)
            || self.tools.iter().any(|(_, r)| r.has_blocking_error())
    }
}

/// Compile an entire request's tool catalog against a `TargetProfile`, including
/// request-wide aggregate limits (Conformance Group B: C24, C25).
pub fn compile_request_tools(
    tools: &[UnifiedTool],
    profile: &TargetProfile,
) -> RequestCompileResult {
    let mut compiled = Vec::with_capacity(tools.len());
    let mut req_diags = Vec::new();
    let mut counts = SchemaCounts::default();
    let mut strict_count = 0usize;

    for tool in tools {
        if tool.name.chars().count() > profile.max_tool_name_len {
            req_diags.push(Diagnostic {
                path: format!("tools.{}.name", tool.name),
                code: "TOOL_NAME_TOO_LONG".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Tool name '{}' exceeds target '{}' max length ({})",
                    tool.name, profile.target_id, profile.max_tool_name_len
                ),
                action: "reject".into(),
            });
        }
        let res = compile_tool_schema(&tool.name, tool.input_schema.as_ref(), tool.strict, profile);
        if tool.strict == Some(true) || profile.supports_strict_grammar {
            strict_count += 1;
            if let Some(schema) = res.wire_schema.as_ref().or(tool.input_schema.as_ref()) {
                count_schema_metrics(schema, 0, &mut counts);
            }
        }
        compiled.push((tool.name.clone(), res));
    }

    if let Some(limit) = profile.max_strict_tools {
        if strict_count > limit {
            req_diags.push(Diagnostic {
                path: "tools".into(),
                code: "AGGREGATE_STRICT_TOOLS_LIMIT_EXCEEDED".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Request has {strict_count} strict tools, exceeding target '{}' limit of {limit}",
                    profile.target_id
                ),
                action: "reject".into(),
            });
        }
    }
    if let Some(limit) = profile.max_aggregate_optional_fields {
        if counts.optional_fields > limit {
            req_diags.push(Diagnostic {
                path: "tools".into(),
                code: "AGGREGATE_OPTIONAL_LIMIT_EXCEEDED".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Request has {} aggregate optional fields, exceeding target '{}' limit of {limit}",
                    counts.optional_fields, profile.target_id
                ),
                action: "reject".into(),
            });
        }
    }
    if let Some(limit) = profile.max_aggregate_union_fields {
        if counts.union_fields > limit {
            req_diags.push(Diagnostic {
                path: "tools".into(),
                code: "AGGREGATE_UNION_LIMIT_EXCEEDED".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Request has {} aggregate union-typed fields, exceeding target '{}' limit of {limit}",
                    counts.union_fields, profile.target_id
                ),
                action: "reject".into(),
            });
        }
    }
    if let Some(limit) = profile.max_aggregate_fields {
        if counts.total_fields > limit {
            req_diags.push(Diagnostic {
                path: "tools".into(),
                code: "AGGREGATE_FIELD_LIMIT_EXCEEDED".into(),
                fidelity: Fidelity::Unsupported,
                enforcement: Enforcement::None,
                distinction_lost: true,
                message: format!(
                    "Request has {} aggregate fields across all tools, exceeding target '{}' limit of {limit}",
                    counts.total_fields, profile.target_id
                ),
                action: "reject".into(),
            });
        }
    }

    RequestCompileResult {
        target_id: profile.target_id.to_owned(),
        tools: compiled,
        diagnostics: req_diags,
    }
}

/// Convert a `UnifiedTool` into an OpenAI Chat Completions wire tool object
/// compiled for `profile`, returning both the wire tool and `CompileResult`.
pub fn unified_tool_to_openai_wire(
    tool: &UnifiedTool,
    profile: &TargetProfile,
) -> (Option<Value>, CompileResult) {
    let compiled =
        compile_tool_schema(&tool.name, tool.input_schema.as_ref(), tool.strict, profile);
    let Some(wire_schema) = compiled.wire_schema.clone() else {
        return (None, compiled);
    };
    let mut func = Map::new();
    func.insert("name".into(), Value::String(tool.name.clone()));
    if let Some(desc) = tool.description.as_deref().filter(|d| !d.trim().is_empty()) {
        func.insert("description".into(), Value::String(desc.to_owned()));
    }
    func.insert("parameters".into(), wire_schema);
    if profile.supports_strict_grammar {
        func.insert("strict".into(), Value::Bool(true));
    } else if let Some(strict) = tool.strict {
        func.insert("strict".into(), Value::Bool(strict));
    }
    let wire = canonicalize_json(&serde_json::json!({
        "type": "function",
        "function": Value::Object(func),
    }));
    (Some(wire), compiled)
}

/// Layer 4 runtime validator: validates decoded tool arguments against the
/// semantic source JSON Schema contract before execution.
pub fn validate_arguments_against_source(
    source_schema: &Value,
    args: &Value,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if !args.is_object() {
        errors.push("$: tool arguments must be a JSON object".into());
        return Err(errors);
    }
    validate_node(source_schema, source_schema, args, "$", 0, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_node(
    root: &Value,
    schema: &Value,
    value: &Value,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) {
    if depth > MAX_SCHEMA_DEPTH {
        errors.push(format!("{path}: schema validation exceeded max depth"));
        return;
    }
    if let Some(b) = schema.as_bool() {
        if !b {
            errors.push(format!(
                "{path}: value is disallowed by boolean schema false"
            ));
        }
        return;
    }
    let Some(map) = schema.as_object() else {
        return;
    };
    if let Some(r) = map.get("$ref").and_then(Value::as_str) {
        if is_external_uri(r) {
            errors.push(format!("{path}: external $ref '{r}' is forbidden"));
            return;
        }
        if let Some(target) = lookup_ref(root, r) {
            validate_node(root, target, value, path, depth + 1, errors);
        } else {
            errors.push(format!("{path}: unresolved internal $ref '{r}'"));
            return;
        }
        // Draft 2020-12: continue evaluating sibling keywords alongside `$ref`.
    }

    if let Some(c) = map.get("const") {
        if value != c {
            errors.push(format!("{path}: expected const {c}, got {value}"));
        }
    }
    if let Some(Value::Array(en)) = map.get("enum") {
        if !en.iter().any(|allowed| allowed == value) {
            errors.push(format!("{path}: value {value} is not in enum {en:?}"));
        }
    }
    if let Some(t) = map.get("type") {
        let allowed: Vec<&str> = match t {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if !allowed.is_empty() && !matches_any_type(value, &allowed) {
            errors.push(format!(
                "{path}: expected type {:?}, got {}",
                allowed,
                value_type_name(value)
            ));
            return;
        }
    }

    if let Some(s) = value.as_str() {
        let char_len = s.chars().count();
        if let Some(min) = map.get("minLength").and_then(Value::as_u64) {
            if (char_len as u64) < min {
                errors.push(format!(
                    "{path}: string length {char_len} is less than minLength {min}"
                ));
            }
        }
        if let Some(max) = map.get("maxLength").and_then(Value::as_u64) {
            if (char_len as u64) > max {
                errors.push(format!(
                    "{path}: string length {char_len} exceeds maxLength {max}"
                ));
            }
        }
        if let Some(pat) = map.get("pattern").and_then(Value::as_str) {
            match RegexBuilder::new(pat).size_limit(1 << 16).build() {
                Ok(re) => {
                    if !re.is_match(s) {
                        errors.push(format!("{path}: string does not match pattern '{pat}'"));
                    }
                }
                Err(_) => errors.push(format!("{path}: invalid regex pattern '{pat}'")),
            }
        }
        if let Some(fmt) = map.get("format").and_then(Value::as_str) {
            if !validate_format(fmt, s) {
                errors.push(format!(
                    "{path}: string '{s}' does not match format '{fmt}'"
                ));
            }
        }
    }

    if let Some(n) = value.as_f64() {
        if let Some(min) = map.get("minimum").and_then(Value::as_f64) {
            if n < min {
                errors.push(format!("{path}: value {n} is less than minimum {min}"));
            }
        }
        if let Some(max) = map.get("maximum").and_then(Value::as_f64) {
            if n > max {
                errors.push(format!("{path}: value {n} exceeds maximum {max}"));
            }
        }
        if let Some(emin) = map.get("exclusiveMinimum").and_then(Value::as_f64) {
            if n <= emin {
                errors.push(format!(
                    "{path}: value {n} must be greater than exclusiveMinimum {emin}"
                ));
            }
        }
        if let Some(emax) = map.get("exclusiveMaximum").and_then(Value::as_f64) {
            if n >= emax {
                errors.push(format!(
                    "{path}: value {n} must be less than exclusiveMaximum {emax}"
                ));
            }
        }
        if let Some(mult) = map.get("multipleOf").and_then(Value::as_f64) {
            if mult.is_finite() && mult > 0.0 && !is_multiple_of(n, mult) {
                errors.push(format!("{path}: value {n} is not a multiple of {mult}"));
            }
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(min) = map.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min {
                errors.push(format!(
                    "{path}: array has {} items, fewer than minItems {min}",
                    arr.len()
                ));
            }
        }
        if let Some(max) = map.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max {
                errors.push(format!(
                    "{path}: array has {} items, more than maxItems {max}",
                    arr.len()
                ));
            }
        }
        if map.get("uniqueItems") == Some(&Value::Bool(true)) && !array_items_unique(arr) {
            errors.push(format!(
                "{path}: array contains duplicate items (uniqueItems: true)"
            ));
        }
        if let Some(Value::Array(prefix)) = map.get("prefixItems") {
            for (i, item) in arr.iter().enumerate() {
                if let Some(ps) = prefix.get(i) {
                    validate_node(root, ps, item, &format!("{path}[{i}]"), depth + 1, errors);
                } else if let Some(rest_schema) = map.get("items") {
                    validate_node(
                        root,
                        rest_schema,
                        item,
                        &format!("{path}[{i}]"),
                        depth + 1,
                        errors,
                    );
                }
            }
        } else if let Some(item_schema) = map.get("items") {
            match item_schema {
                Value::Array(tuple) => {
                    for (i, item) in arr.iter().enumerate() {
                        if let Some(ts) = tuple.get(i) {
                            validate_node(
                                root,
                                ts,
                                item,
                                &format!("{path}[{i}]"),
                                depth + 1,
                                errors,
                            );
                        } else if let Some(addl) = map.get("additionalItems") {
                            validate_node(
                                root,
                                addl,
                                item,
                                &format!("{path}[{i}]"),
                                depth + 1,
                                errors,
                            );
                        }
                    }
                }
                _ => {
                    for (i, item) in arr.iter().enumerate() {
                        validate_node(
                            root,
                            item_schema,
                            item,
                            &format!("{path}[{i}]"),
                            depth + 1,
                            errors,
                        );
                    }
                }
            }
        }
    }

    if let Some(obj) = value.as_object() {
        if let Some(min_props) = map.get("minProperties").and_then(Value::as_u64) {
            if (obj.len() as u64) < min_props {
                errors.push(format!(
                    "{path}: object has {} properties, fewer than minProperties {min_props}",
                    obj.len()
                ));
            }
        }
        if let Some(max_props) = map.get("maxProperties").and_then(Value::as_u64) {
            if (obj.len() as u64) > max_props {
                errors.push(format!(
                    "{path}: object has {} properties, more than maxProperties {max_props}",
                    obj.len()
                ));
            }
        }
        if let Some(Value::Array(req)) = map.get("required") {
            for r in req.iter().filter_map(Value::as_str) {
                if !obj.contains_key(r) {
                    errors.push(format!("{path}.{r}: missing required property"));
                }
            }
        }
        let props = map.get("properties").and_then(Value::as_object);
        for (k, v) in obj {
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                validate_node(
                    root,
                    prop_schema,
                    v,
                    &format!("{path}.{k}"),
                    depth + 1,
                    errors,
                );
            } else if let Some(ap) = map.get("additionalProperties") {
                match ap {
                    Value::Bool(false) => {
                        errors.push(format!(
                            "{path}.{k}: additional property not allowed (additionalProperties: false)"
                        ));
                    }
                    Value::Object(_) => {
                        validate_node(root, ap, v, &format!("{path}.{k}"), depth + 1, errors);
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(Value::Array(branches)) = map.get("anyOf") {
        let ok = branches.iter().any(|b| {
            let mut sub = Vec::new();
            validate_node(root, b, value, path, depth + 1, &mut sub);
            sub.is_empty()
        });
        if !ok {
            errors.push(format!("{path}: value did not match any branch of anyOf"));
        }
    }
    if let Some(Value::Array(branches)) = map.get("oneOf") {
        let matches = branches
            .iter()
            .filter(|b| {
                let mut sub = Vec::new();
                validate_node(root, b, value, path, depth + 1, &mut sub);
                sub.is_empty()
            })
            .count();
        if matches != 1 {
            errors.push(format!(
                "{path}: value matched {matches} branches of oneOf (expected exactly 1)"
            ));
        }
    }
    if let Some(Value::Array(branches)) = map.get("allOf") {
        for b in branches {
            validate_node(root, b, value, path, depth + 1, errors);
        }
    }
    if let Some(not_schema) = map.get("not") {
        let mut sub = Vec::new();
        validate_node(root, not_schema, value, path, depth + 1, &mut sub);
        if sub.is_empty() {
            errors.push(format!("{path}: value must not match negated 'not' schema"));
        }
    }
}

fn is_multiple_of(num: f64, mult: f64) -> bool {
    if !num.is_finite() || !mult.is_finite() || mult <= 0.0 {
        return false;
    }
    let ratio = num / mult;
    let rounded = ratio.round();
    if !rounded.is_finite() {
        return false;
    }
    let eps = 1e-9_f64.max(1e-9 * ratio.abs());
    (ratio - rounded).abs() <= eps
}

fn json_values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => match (na.as_f64(), nb.as_f64()) {
            (Some(fa), Some(fb)) => fa == fb,
            _ => na == nb,
        },
        (Value::Array(aa), Value::Array(ab)) => {
            aa.len() == ab.len()
                && aa
                    .iter()
                    .zip(ab.iter())
                    .all(|(x, y)| json_values_equal(x, y))
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, va)| ob.get(k).is_some_and(|vb| json_values_equal(va, vb)))
        }
        _ => a == b,
    }
}

fn array_items_unique(arr: &[Value]) -> bool {
    for i in 0..arr.len() {
        for j in (i + 1)..arr.len() {
            if json_values_equal(&arr[i], &arr[j]) {
                return false;
            }
        }
    }
    true
}

fn validate_rfc3339_time(s: &str) -> bool {
    if !s.is_ascii() || s.len() < 9 {
        return false;
    }
    let b = s.as_bytes();
    if !(b[2] == b':'
        && b[5] == b':'
        && b[0..2].iter().all(u8::is_ascii_digit)
        && b[3..5].iter().all(u8::is_ascii_digit)
        && b[6..8].iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    let hh = s[0..2].parse::<u32>().unwrap_or(99);
    let mm = s[3..5].parse::<u32>().unwrap_or(99);
    let ss = s[6..8].parse::<u32>().unwrap_or(99);
    if hh > 23 || mm > 59 || ss > 60 {
        return false;
    }
    let mut rest = &s[8..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return false;
        }
        rest = &after_dot[frac_len..];
    }
    if rest == "Z" || rest == "z" {
        return true;
    }
    if rest.len() == 6 {
        let rb = rest.as_bytes();
        let sign_ok = rb[0] == b'+' || rb[0] == b'-';
        let digits_ok = rb[3] == b':'
            && rb[1..3].iter().all(u8::is_ascii_digit)
            && rb[4..6].iter().all(u8::is_ascii_digit);
        if sign_ok && digits_ok {
            let oh = rest[1..3].parse::<u32>().unwrap_or(99);
            let om = rest[4..6].parse::<u32>().unwrap_or(99);
            return oh <= 23 && om <= 59;
        }
    }
    false
}

fn matches_any_type(value: &Value, allowed: &[&str]) -> bool {
    allowed.iter().any(|t| match *t {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value
                    .as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        "number" => value.is_number(),
        _ => false,
    })
}

fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate_format(fmt: &str, s: &str) -> bool {
    match fmt {
        "date" => {
            if !s.is_ascii() || s.len() != 10 {
                return false;
            }
            let b = s.as_bytes();
            b[4] == b'-'
                && b[7] == b'-'
                && b[0..4].iter().all(u8::is_ascii_digit)
                && b[5..7].iter().all(u8::is_ascii_digit)
                && b[8..10].iter().all(u8::is_ascii_digit)
                && (1..=12).contains(&s[5..7].parse::<u32>().unwrap_or(0))
                && (1..=31).contains(&s[8..10].parse::<u32>().unwrap_or(0))
        }
        "time" => validate_rfc3339_time(s),
        "date-time" => {
            if !s.is_ascii() || s.len() < 20 {
                return false;
            }
            let b = s.as_bytes();
            (b[10] == b'T' || b[10] == b't')
                && validate_format("date", &s[..10])
                && validate_rfc3339_time(&s[11..])
        }
        "duration" => {
            if !s.is_ascii() || s.len() < 2 || !s.starts_with('P') {
                return false;
            }
            s.bytes().skip(1).all(|c| {
                c.is_ascii_digit()
                    || matches!(c, b'Y' | b'M' | b'W' | b'D' | b'T' | b'H' | b'S' | b'.')
            })
        }
        "email" => {
            let Some((local, domain)) = s.split_once('@') else {
                return false;
            };
            !local.is_empty()
                && !local.chars().any(char::is_whitespace)
                && !domain.chars().any(char::is_whitespace)
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        }
        "hostname" => {
            if !s.is_ascii() || s.is_empty() || s.len() > 253 {
                return false;
            }
            s.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        }
        "uri" => {
            let Some((scheme, rest)) = s.split_once(':') else {
                return false;
            };
            !rest.is_empty()
                && !s.chars().any(char::is_whitespace)
                && scheme.is_ascii()
                && scheme
                    .bytes()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        }
        "uuid" => uuid::Uuid::parse_str(s).is_ok(),
        "ipv4" => s.parse::<std::net::Ipv4Addr>().is_ok(),
        "ipv6" => s.parse::<std::net::Ipv6Addr>().is_ok(),
        _ => true,
    }
}
