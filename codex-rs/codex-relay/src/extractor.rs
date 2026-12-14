use crate::{
    config::Config,
    error::{Failure, Result},
};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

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
        for (key, value) in &request.extra {
            match key.as_str() {
                "previous_response_id" if value.is_null() => {}
                "service_tier"
                | "stream_options"
                | "request_country"
                | "access_programs"
                | "prompt_cache_options"
                    if value.is_null() => {}
                _ => {
                    let mut error = Failure::bad("unsupported_field");
                    if key.len() <= 64
                        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        error.field = Some(key.clone());
                    }
                    return Err(error);
                }
            }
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
            .as_array_mut()
            .filter(|v| !v.is_empty())
            .ok_or_else(Failure::invalid)?;
        let has_instructions = validate_history(items, config)?;
        if request
            .instructions
            .as_ref()
            .is_none_or(|s| s.trim().is_empty())
        {
            let default = if has_instructions {
                "Follow the supplied instructions.".to_owned()
            } else {
                config
                    .instructions
                    .clone()
                    .unwrap_or_else(|| "You are a helpful coding assistant.".to_owned())
            };
            request.instructions = Some(default);
        }
        if let Some(text) = &mut request.instructions {
            filter(text, config, true)?;
        }
        Ok(request)
    }

    fn validate_options(&mut self, config: &Config) -> Result<()> {
        let mut names = HashSet::new();
        for tool in self.tools.iter_mut().flatten() {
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
        if let Some(text) = &mut self.text {
            if !text.is_object()
                || text
                    .get("verbosity")
                    .is_some_and(|v| !matches!(v.as_str(), Some("low" | "medium" | "high")))
            {
                return Err(Failure::invalid());
            }
            if let Some(format) = text.get_mut("format") {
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

fn validate_tool(tool: &mut Value, config: &Config, allow_namespace: bool) -> Result<()> {
    if tool["name"].as_str().is_none_or(str::is_empty) {
        return Err(Failure::invalid());
    }
    match tool["type"].as_str() {
        Some("function" | "custom") => {}
        Some("namespace") if allow_namespace => {
            let children = tool
                .get_mut("tools")
                .and_then(Value::as_array_mut)
                .ok_or_else(Failure::invalid)?;
            for child in children {
                validate_tool(child, config, false)?;
            }
        }
        _ => return Err(Failure::bad("unsupported_tool")),
    }
    if let Some(Value::String(s)) = tool.get_mut("description") {
        filter(s, config, true)?;
    }
    if let Some(params) = tool.get_mut("parameters") {
        if !params.is_object() {
            return Err(Failure::invalid());
        }
        protected(params, config)?;
    }
    Ok(())
}

fn filter(text: &mut String, config: &Config, rewrite: bool) -> Result<()> {
    for (index, rule) in config.blocked.iter().enumerate() {
        if text.contains(rule) {
            let mut error = Failure::bad("policy_rejected");
            error.field = Some(format!("rule_{}", index + 1));
            return Err(error);
        }
    }
    for prefix in &config.prefixes {
        if text.contains(prefix) {
            if !rewrite {
                return Err(Failure::bad("policy_rejected"));
            }
            *text = text.replace(prefix, "<home>");
        }
    }
    Ok(())
}

fn protected(value: &mut Value, config: &Config) -> Result<()> {
    match value {
        Value::String(s) => filter(s, config, false)?,
        Value::Array(a) => {
            for item in a {
                protected(item, config)?;
            }
        }
        Value::Object(obj) => {
            for item in obj.values_mut() {
                protected(item, config)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn content(value: &mut Value, config: &Config) -> Result<()> {
    match value {
        Value::String(s) => filter(s, config, true),
        Value::Array(parts) => {
            for part in parts {
                match part["type"].as_str() {
                    Some("input_text" | "output_text" | "summary_text" | "reasoning_text") => {
                        let Some(Value::String(s)) = part.get_mut("text") else {
                            return Err(Failure::invalid());
                        };
                        filter(s, config, true)?;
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

fn validate_history(items: &mut [Value], config: &Config) -> Result<bool> {
    let invalid = || Failure::bad("invalid_tool_history");
    let mut calls = HashMap::new();
    let mut instructions = false;
    for item in items {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message")
            .to_owned();
        if kind != "reasoning" && item.get("encrypted_content").is_some() {
            return Err(Failure::invalid());
        }
        match kind.as_str() {
            "additional_tools" if item["role"] == "developer" => {
                let tools = item
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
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
                let data = item.get_mut("content").ok_or_else(Failure::invalid)?;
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
                    if let Some(v) = item.get_mut(key)
                        && !v.is_null()
                    {
                        content(v, config)?;
                    }
                }
            }
            "function_call" | "custom_tool_call" => {
                let id = item["call_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(invalid)?
                    .to_owned();
                let key = if kind == "function_call" {
                    "arguments"
                } else {
                    "input"
                };
                if item["name"].as_str().is_none_or(str::is_empty)
                    || calls.insert(id, kind).is_some()
                {
                    return Err(invalid());
                }
                let Some(Value::String(args)) = item.get_mut(key) else {
                    return Err(invalid());
                };
                filter(args, config, false)?;
                if key == "arguments" {
                    let mut parsed: Value = serde_json::from_str(args).map_err(|_| invalid())?;
                    protected(&mut parsed, config)?;
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let id = item["call_id"].as_str().ok_or_else(invalid)?;
                let call = calls.get_mut(id).ok_or_else(invalid)?;
                if Some(call.as_str()) != kind.strip_suffix("_output") {
                    return Err(invalid());
                }
                call.clear();
                content(item.get_mut("output").ok_or_else(invalid)?, config)?;
            }
            _ => return Err(Failure::bad("unsupported_input")),
        }
    }
    Ok(instructions)
}
