use crate::{
    config::Config,
    error::{Failure, Result},
};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

#[derive(Deserialize, Serialize)]
pub struct RelayRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include: Option<Vec<String>>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    store: bool,
    #[serde(default)]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing)]
    client_metadata: Option<Value>,
    #[serde(flatten, skip_serializing)]
    extra: BTreeMap<String, Value>,
}

pub fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str().map_err(|_| Failure::invalid()))
        .transpose()?;
    if values.next().is_some() {
        return Err(Failure::invalid());
    }
    Ok(value)
}

fn turn_id(meta: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Metadata {
        turn_id: Option<String>,
    }
    let invalid = || Failure::bad("invalid_turn_metadata");
    let id = serde_json::from_str::<Metadata>(meta)
        .map_err(|_| invalid())?
        .turn_id;
    if id
        .as_ref()
        .is_some_and(|id| id.len() > 128 || id.trim().is_empty())
    {
        return Err(invalid());
    }
    Ok(id)
}

impl RelayRequest {
    pub fn turn(&self, headers: &HeaderMap) -> Result<Option<String>> {
        let name = codex_api::X_CODEX_TURN_METADATA_HEADER;
        let header = single(headers, name)?.map(turn_id).transpose()?.flatten();
        let meta = self.client_metadata.as_ref().and_then(|m| m.get(name));
        let body = match meta {
            Some(Value::String(s)) => turn_id(s)?,
            Some(_) => return Err(Failure::bad("invalid_turn_metadata")),
            None => None,
        };
        if header.is_some() && body.is_some() && header != body {
            return Err(Failure::bad("invalid_turn_metadata"));
        }
        Ok(header.or(body))
    }

    pub fn parse(raw: &[u8], config: &Config) -> Result<Self> {
        let mut request: Self = serde_json::from_slice(raw).map_err(|_| Failure::invalid())?;
        if !config.models.contains(&request.model) {
            return Err(Failure::bad("model_not_allowed"));
        }
        if request
            .extra
            .get("previous_response_id")
            .is_some_and(|v| !v.is_null())
        {
            return Err(Failure::bad("unsupported_field"));
        }
        if !request.extra.is_empty() {
            if config.strict_fields {
                return Err(Failure::bad("unsupported_field"));
            }
            println!(
                "{}",
                json!({"level":"warn", "event":"ignored_fields", "count":request.extra.len()})
            );
            request.extra.clear();
        }
        request.stream = true;
        request.store = false;
        request.prompt_cache_key = None;
        request.validate_options(config)?;
        if let Some(text) = request.input.as_str() {
            request.input = json!([{"type":"message","role":"user","content":text}]);
        }
        let items = request
            .input
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or_else(Failure::invalid)?;
        let has_instructions = validate_history(items, config)?;
        if request
            .instructions
            .as_ref()
            .is_none_or(|s| s.trim().is_empty())
        {
            request.instructions = if has_instructions {
                None
            } else {
                Some(
                    config
                        .instructions
                        .clone()
                        .unwrap_or_else(|| "You are a helpful coding assistant.".to_owned()),
                )
            };
        }
        if let Some(text) = &request.instructions {
            filter(text, config)?;
        }
        Ok(request)
    }

    fn validate_options(&self, config: &Config) -> Result<()> {
        let mut names = HashSet::new();
        for tool in self.tools.iter().flatten() {
            validate_tool(tool, config, true)?;
            if !names.insert(tool["name"].as_str().ok_or_else(Failure::invalid)?) {
                return Err(Failure::invalid());
            }
        }
        if let Some(choice) = &self.tool_choice {
            match choice.as_str() {
                Some("auto" | "none") => {}
                Some("required") if !names.is_empty() => {}
                None if matches!(choice["type"].as_str(), Some("function" | "custom"))
                    && choice["name"].as_str().is_some_and(|s| names.contains(s)) => {}
                _ => return Err(Failure::invalid()),
            }
        }
        if let Some(include) = &self.include
            && include.iter().any(|s| s != "reasoning.encrypted_content")
        {
            return Err(Failure::bad("unsupported_include"));
        }
        if let Some(reasoning) = &self.reasoning {
            if !reasoning.is_object()
                || !matches!(reasoning.get("effort"), None | Some(Value::Null))
                    && !matches!(
                        reasoning["effort"].as_str(),
                        Some(
                            "none"
                                | "minimal"
                                | "low"
                                | "medium"
                                | "high"
                                | "xhigh"
                                | "max"
                                | "ultra"
                        )
                    )
            {
                return Err(Failure::invalid());
            }
            if let Some(summary) = reasoning.get("summary")
                && !summary.is_null()
                && !matches!(summary.as_str(), Some("auto" | "concise" | "detailed"))
            {
                return Err(Failure::invalid());
            }
        }
        if let Some(text) = &self.text {
            if !text.is_object()
                || text
                    .get("verbosity")
                    .is_some_and(|v| !matches!(v.as_str(), Some("low" | "medium" | "high")))
            {
                return Err(Failure::invalid());
            }
            if let Some(format) = text.get("format") {
                if !matches!(
                    format["type"].as_str(),
                    Some("text" | "json_object" | "json_schema")
                ) {
                    return Err(Failure::invalid());
                }
                protected(format, config)?;
            }
        }
        Ok(())
    }
}

fn validate_tool(tool: &Value, config: &Config, allow_namespace: bool) -> Result<()> {
    if tool["name"].as_str().is_none_or(str::is_empty) {
        return Err(Failure::invalid());
    }
    match tool["type"].as_str() {
        Some("function" | "custom") => {}
        Some("namespace") if allow_namespace => {
            let children = tool
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(Failure::invalid)?;
            for child in children {
                validate_tool(child, config, false)?;
            }
        }
        _ => return Err(Failure::bad("unsupported_tool")),
    }
    if let Some(Value::String(s)) = tool.get("description") {
        filter(s, config)?;
    }
    if let Some(params) = tool.get("parameters") {
        if !params.is_object() {
            return Err(Failure::invalid());
        }
        protected(params, config)?;
    }
    Ok(())
}

fn filter(text: &str, config: &Config) -> Result<()> {
    for (index, rule) in config.blocked.iter().enumerate() {
        if text.contains(rule) {
            let mut error = Failure::bad("policy_rejected");
            error.field = Some(format!("rule_{}", index + 1));
            return Err(error);
        }
    }
    if codex_secrets::redact_secrets(text.to_owned()) != text {
        return Err(Failure::bad("policy_rejected"));
    }
    Ok(())
}

fn protected(value: &Value, config: &Config) -> Result<()> {
    match value {
        Value::String(s) => filter(s, config)?,
        Value::Array(a) => {
            for item in a {
                protected(item, config)?;
            }
        }
        Value::Object(obj) => {
            for item in obj.values() {
                protected(item, config)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn content(value: &Value, config: &Config) -> Result<()> {
    match value {
        Value::String(s) => filter(s, config),
        Value::Array(parts) => {
            for part in parts {
                match part["type"].as_str() {
                    Some("input_text" | "output_text" | "summary_text" | "reasoning_text") => {
                        let Some(Value::String(s)) = part.get("text") else {
                            return Err(Failure::invalid());
                        };
                        filter(s, config)?;
                    }
                    Some("input_image") if part["image_url"].is_string() => {}
                    _ => return Err(Failure::invalid()),
                }
            }
            Ok(())
        }
        _ => Err(Failure::invalid()),
    }
}

fn validate_history(items: &[Value], config: &Config) -> Result<bool> {
    let invalid = || Failure::bad("invalid_tool_history");
    let mut outputs = HashSet::new();
    let mut instructions = false;
    for item in items {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        if kind != "reasoning" && item.get("encrypted_content").is_some() {
            return Err(Failure::invalid());
        }
        match kind {
            "additional_tools" if item["role"] == "developer" => {
                let tools = item
                    .get("tools")
                    .and_then(Value::as_array)
                    .ok_or_else(Failure::invalid)?;
                for tool in tools {
                    validate_tool(tool, config, true)?;
                }
            }
            "message" => {
                let role = item["role"].as_str().ok_or_else(Failure::invalid)?;
                if !matches!(role, "developer" | "system" | "user" | "assistant") {
                    return Err(Failure::invalid());
                }
                let base = matches!(role, "developer" | "system");
                let data = item.get("content").ok_or_else(Failure::invalid)?;
                content(data, config)?;
                let nonempty = |text: &str| !text.trim().is_empty();
                instructions |= base
                    && (data.as_str().is_some_and(nonempty)
                        || data.as_array().is_some_and(|parts| {
                            parts
                                .iter()
                                .any(|p| p["text"].as_str().is_some_and(nonempty))
                        }));
            }
            "reasoning" => {
                if let Some(v) = item.get("encrypted_content")
                    && !v.is_null()
                    && v.as_str()
                        .is_none_or(|s| s.is_empty() || s.len() > config.max_body)
                {
                    return Err(Failure::invalid());
                }
                for key in ["summary", "content"] {
                    if let Some(v) = item.get(key)
                        && !v.is_null()
                    {
                        content(v, config)?;
                    }
                }
            }
            "function_call" | "custom_tool_call" => {
                let key = if kind == "function_call" {
                    "arguments"
                } else {
                    "input"
                };
                if item["name"].as_str().is_none_or(str::is_empty)
                    || item["call_id"].as_str().is_none_or(str::is_empty)
                {
                    return Err(invalid());
                }
                let Some(Value::String(args)) = item.get(key) else {
                    return Err(invalid());
                };
                filter(args, config)?;
                if key == "arguments" {
                    let parsed: Value = serde_json::from_str(args).map_err(|_| invalid())?;
                    protected(&parsed, config)?;
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let id = item["call_id"].as_str().ok_or_else(invalid)?;
                if id.is_empty() || !outputs.insert(id) {
                    return Err(invalid());
                }
                content(item.get("output").ok_or_else(invalid)?, config)?;
            }
            _ => return Err(Failure::bad("unsupported_input")),
        }
    }
    Ok(instructions)
}
