//! Translation between Anthropic's Messages API and the OpenAI-compatible
//! chat-completions API that FreePi exposes.
//!
//! The goal is practical Claude Code / Anthropic SDK compatibility: text,
//! images, tool definitions, tool calls, tool results, streaming text, and
//! usage. Unknown Anthropic-only blocks are ignored rather than forwarded.

use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Request: Anthropic Messages -> OpenAI chat completions
// ---------------------------------------------------------------------------

fn text_blocks(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn image_part(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    let url = match source.get("type").and_then(Value::as_str)? {
        "base64" => {
            let media_type = source.get("media_type").and_then(Value::as_str)?;
            let data = source.get("data").and_then(Value::as_str)?;
            format!("data:{media_type};base64,{data}")
        }
        "url" => source.get("url").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    Some(json!({ "type": "image_url", "image_url": { "url": url } }))
}

fn push_text_part(parts: &mut Vec<Value>, text: &str) {
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
}

fn user_content(parts: Vec<Value>) -> Value {
    if parts
        .iter()
        .all(|part| part.get("type").and_then(Value::as_str) == Some("text"))
    {
        let text = parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        Value::String(text)
    } else {
        Value::Array(parts)
    }
}

/// Content of a tool_result block. Images can travel inside a tool result in
/// Anthropic's API, so they are lifted into a following user message.
fn tool_result_content(block: &Value) -> (String, Vec<Value>) {
    let mut images = Vec::new();
    let content = match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            for part in blocks {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(value) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(value);
                        }
                    }
                    Some("image") => {
                        if let Some(image) = image_part(part) {
                            images.push(image);
                        }
                    }
                    _ => {}
                }
            }
            text
        }
        Some(other) => other.to_string(),
        None => String::new(),
    };
    (content, images)
}

fn tool_choice(value: &Value) -> Option<Value> {
    match value.get("type").and_then(Value::as_str)? {
        "auto" => Some(Value::String("auto".to_string())),
        "any" => Some(Value::String("required".to_string())),
        "none" => Some(Value::String("none".to_string())),
        "tool" => value
            .get("name")
            .and_then(Value::as_str)
            .map(|name| json!({ "type": "function", "function": { "name": name } })),
        _ => None,
    }
}

/// Convert an Anthropic Messages request into an OpenAI chat-completions body.
pub fn anthropic_request_to_openai(request: &Value) -> Result<Value, String> {
    let Some(messages) = request.get("messages").and_then(Value::as_array) else {
        return Err("messages must be an array".to_string());
    };
    if messages.is_empty() {
        return Err("messages must not be empty".to_string());
    }

    let mut openai_messages: Vec<Value> = Vec::new();

    if let Some(system) = request.get("system") {
        let system = text_blocks(system);
        if !system.trim().is_empty() {
            openai_messages.push(json!({ "role": "system", "content": system }));
        }
    }

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| "each message needs a role".to_string())?;
        let content = message.get("content").cloned().unwrap_or(Value::Null);

        match role {
            "assistant" => {
                let mut text = String::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                match &content {
                    Value::String(value) => text = value.clone(),
                    Value::Array(blocks) => {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(value) = block.get("text").and_then(Value::as_str) {
                                        if !text.is_empty() {
                                            text.push('\n');
                                        }
                                        text.push_str(value);
                                    }
                                }
                                Some("tool_use") => {
                                    let id = block
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .filter(|id| !id.is_empty())
                                        .map(str::to_string)
                                        .unwrap_or_else(|| {
                                            format!("toolu_{}", uuid::Uuid::new_v4().simple())
                                        });
                                    let name =
                                        block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let input =
                                        block.get("input").cloned().unwrap_or_else(|| json!({}));
                                    tool_calls.push(json!({
                                        "id": id,
                                        "type": "function",
                                        "function": {
                                            "name": name,
                                            "arguments": input.to_string(),
                                        }
                                    }));
                                }
                                // thinking, redacted_thinking and server-tool blocks
                                // are not meaningful to a plain OpenAI upstream.
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if text.trim().is_empty() && tool_calls.is_empty() {
                    continue;
                }
                let mut object = Map::new();
                object.insert("role".into(), Value::String("assistant".into()));
                object.insert(
                    "content".into(),
                    if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text)
                    },
                );
                if !tool_calls.is_empty() {
                    object.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                openai_messages.push(Value::Object(object));
            }
            "user" => {
                let mut tool_messages: Vec<Value> = Vec::new();
                let mut parts: Vec<Value> = Vec::new();
                let mut tool_images: Vec<Value> = Vec::new();

                match &content {
                    Value::String(text) => {
                        if !text.is_empty() {
                            openai_messages.push(json!({ "role": "user", "content": text }));
                        }
                        continue;
                    }
                    Value::Array(blocks) => {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        push_text_part(&mut parts, text);
                                    }
                                }
                                Some("image") => {
                                    if let Some(image) = image_part(block) {
                                        parts.push(image);
                                    }
                                }
                                Some("tool_result") => {
                                    let tool_use_id = block
                                        .get("tool_use_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    let (text, images) = tool_result_content(block);
                                    let tool_text = if text.is_empty() && !images.is_empty() {
                                        "[image attached]".to_string()
                                    } else {
                                        text
                                    };
                                    tool_messages.push(json!({
                                        "role": "tool",
                                        "tool_call_id": tool_use_id,
                                        "content": tool_text,
                                    }));
                                    tool_images.extend(images);
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }

                // OpenAI expects tool messages immediately after the assistant
                // tool_calls message. They are emitted before any user content.
                openai_messages.extend(tool_messages);
                if !tool_images.is_empty() {
                    parts.extend(tool_images);
                }
                if !parts.is_empty() {
                    openai_messages.push(json!({ "role": "user", "content": user_content(parts) }));
                }
            }
            other => return Err(format!("unsupported message role: {other}")),
        }
    }

    let mut openai = Map::new();
    if let Some(model) = request.get("model").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        openai.insert("model".into(), Value::String(model.to_string()));
    }
    openai.insert("messages".into(), Value::Array(openai_messages));

    for key in ["max_tokens", "temperature", "top_p"] {
        if let Some(value) = request.get(key).filter(|value| !value.is_null()) {
            openai.insert(key.into(), value.clone());
        }
    }
    if let Some(stream) = request.get("stream").and_then(Value::as_bool) {
        openai.insert("stream".into(), Value::Bool(stream));
        if stream {
            // Ask the OpenAI-compatible upstream for its final usage chunk so
            // output tokens (and, when available, prompt tokens) are real.
            openai.insert("stream_options".into(), json!({ "include_usage": true }));
        }
    }

    if let Some(stop) = request.get("stop_sequences").and_then(Value::as_array)
        && !stop.is_empty()
    {
        openai.insert("stop".into(), Value::Array(stop.clone()));
    }

    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        let tools: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                let name = tool.get("name").and_then(Value::as_str)?;
                let mut function = Map::new();
                function.insert("name".into(), Value::String(name.to_string()));
                if let Some(description) = tool.get("description").and_then(Value::as_str) {
                    function.insert("description".into(), Value::String(description.to_string()));
                }
                let parameters = tool
                    .get("input_schema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                function.insert("parameters".into(), parameters);
                Some(json!({ "type": "function", "function": function }))
            })
            .collect();
        if !tools.is_empty() {
            openai.insert("tools".into(), Value::Array(tools));
        }
    }

    if let Some(choice) = request.get("tool_choice") {
        if let Some(mapped) = tool_choice(choice) {
            openai.insert("tool_choice".into(), mapped);
        }
        if choice
            .get("disable_parallel_tool_use")
            .and_then(Value::as_bool)
            == Some(true)
        {
            openai.insert("parallel_tool_calls".into(), Value::Bool(false));
        }
    }

    if let Some(user) = request
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Value::as_str)
        .filter(|user| !user.is_empty())
    {
        openai.insert("user".into(), Value::String(user.to_string()));
    }

    Ok(Value::Object(openai))
}

// ---------------------------------------------------------------------------
// Response: OpenAI -> Anthropic (non-streaming)
// ---------------------------------------------------------------------------

fn message_id(upstream_id: Option<&str>) -> String {
    match upstream_id.filter(|id| !id.is_empty()) {
        Some(id) if id.starts_with("msg_") => id.to_string(),
        Some(id) => format!("msg_{id}"),
        None => format!("msg_{}", uuid::Uuid::new_v4().simple()),
    }
}

fn response_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn stop_reason(finish_reason: Option<&str>, has_tools: bool) -> &'static str {
    if has_tools {
        return "tool_use";
    }
    match finish_reason {
        Some("length") => "max_tokens",
        Some("tool_calls") | Some("function_call") => "tool_use",
        Some("content_filter") => "end_turn",
        _ => "end_turn",
    }
}

fn parse_tool_input(arguments: &str) -> Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| {
        if arguments.trim().is_empty() {
            json!({})
        } else {
            json!({ "_raw": arguments })
        }
    })
}

/// Anthropic clients concatenate input_json_delta fragments and JSON.parse the
/// result. Emit a valid JSON object even when the upstream tool call has no
/// arguments (or malformed fragments), just like the non-streaming path.
fn normalize_tool_arguments(arguments: &str) -> String {
    if arguments.trim().is_empty() {
        return "{}".to_string();
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(_) => arguments.to_string(),
        Err(_) => parse_tool_input(arguments).to_string(),
    }
}

/// Convert a successful OpenAI chat-completions body into an Anthropic
/// message body.
pub fn openai_response_to_anthropic(
    response: &Value,
    requested_model: &str,
) -> Result<Value, String> {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| "FreePi returned no choices".to_string())?;
    let message = choice.get("message").cloned().unwrap_or(Value::Null);
    let mut content = Vec::new();

    let text = response_text(message.get("content").unwrap_or(&Value::Null));
    if !text.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }

    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for tool_call in tool_calls {
            let function = tool_call.get("function").cloned().unwrap_or(Value::Null);
            let id = tool_call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4().simple()));
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let arguments = function
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": parse_tool_input(arguments),
            }));
        }
    }

    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }

    let has_tools = content
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
    let finish_reason = choice.get("finish_reason").and_then(Value::as_str);
    let usage = response.get("usage").cloned().unwrap_or(Value::Null);
    let input_tokens = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let model = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or(requested_model);

    Ok(json!({
        "id": message_id(response.get("id").and_then(Value::as_str)),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(finish_reason, has_tools),
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
        }
    }))
}

// ---------------------------------------------------------------------------
// Streaming: OpenAI chat-completions SSE -> Anthropic Messages SSE
// ---------------------------------------------------------------------------

fn sse(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

#[derive(Default)]
struct ToolCallAccum {
    id: String,
    name: String,
    arguments: String,
}

pub fn estimate_input_tokens(request: &Value) -> u64 {
    // Do not count base64 image bytes as text tokens. Count readable strings
    // (prompts, system, tool descriptions/schemas) and a rough share of keys.
    fn count(value: &Value, chars: &mut usize) {
        match value {
            Value::String(text) => *chars += text.chars().count(),
            Value::Array(items) => {
                for item in items {
                    count(item, chars);
                }
            }
            Value::Object(map) => {
                for (key, value) in map {
                    if matches!(key.as_str(), "data" | "signature" | "cache_control") {
                        continue;
                    }
                    *chars += key.chars().count();
                    count(value, chars);
                }
            }
            _ => {}
        }
    }
    let mut chars = 0;
    count(request, &mut chars);
    ((chars as u64) / 4).max(1)
}

fn read_delta_text(delta: &Value) -> Option<String> {
    match delta.get("content") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(parts)) => {
            let text = parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

pub struct AnthropicStream {
    message_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    started: bool,
    text_open: bool,
    next_index: usize,
    tool_calls: BTreeMap<u64, ToolCallAccum>,
    finish_reason: Option<String>,
    failed: bool,
    finished: bool,
    text_chars: usize,
    argument_chars: usize,
}

impl AnthropicStream {
    pub fn new(model: String, input_tokens: u64) -> Self {
        Self {
            message_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            model,
            input_tokens,
            output_tokens: 0,
            started: false,
            text_open: false,
            next_index: 0,
            tool_calls: BTreeMap::new(),
            finish_reason: None,
            failed: false,
            finished: false,
            text_chars: 0,
            argument_chars: 0,
        }
    }

    pub fn start_event(&mut self) -> String {
        self.started = true;
        sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": { "input_tokens": self.input_tokens, "output_tokens": 0 }
                }
            }),
        )
    }

    fn fail(&mut self, message: &str) -> String {
        self.failed = true;
        self.finished = true;
        sse(
            "error",
            json!({
                "type": "error",
                "error": { "type": "api_error", "message": message }
            }),
        )
    }

    /// Public error hook used when the transport dies before `[DONE]`.
    pub fn error_event(&mut self, message: &str) -> String {
        if self.finished {
            return String::new();
        }
        self.fail(message)
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// True once the upstream sent a non-empty OpenAI finish_reason. Used to
    /// distinguish a clean upstream close from a truncated stream.
    pub fn saw_finish_reason(&self) -> bool {
        self.finish_reason.is_some()
    }

    /// Convert one OpenAI SSE chunk into zero or more Anthropic SSE events.
    pub fn handle_chunk(&mut self, chunk: &Value) -> String {
        if self.finished {
            return String::new();
        }
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .unwrap_or("FreePi reported a stream error");
            return self.fail(message);
        }

        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            if let Some(value) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.input_tokens = value;
            }
            if let Some(value) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.output_tokens = value;
            }
        }

        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return String::new();
        };
        let mut out = String::new();

        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if let Some(text) = read_delta_text(delta)
                    && !text.is_empty()
                {
                    if !self.text_open {
                        let index = self.next_index;
                        self.next_index += 1;
                        self.text_open = true;
                        out.push_str(&sse(
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": index,
                                "content_block": { "type": "text", "text": "" }
                            }),
                        ));
                    }
                    self.text_chars += text.chars().count();
                    out.push_str(&sse(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": self.next_index - 1,
                            "delta": { "type": "text_delta", "text": text }
                        }),
                    ));
                }

                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tool_call in tool_calls {
                        // Standard OpenAI always includes `index`. Some lenient
                        // providers omit it on parallel calls; use the id when
                        // present, otherwise continue the most recent call.
                        let index = tool_call
                            .get("index")
                            .and_then(Value::as_u64)
                            .or_else(|| {
                                tool_call
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|id| !id.is_empty())
                                    .map(|id| {
                                        self.tool_calls
                                            .iter()
                                            .find(|(_, call)| call.id == id)
                                            .map(|(index, _)| *index)
                                            .unwrap_or_else(|| {
                                                self.tool_calls
                                                    .keys()
                                                    .next_back()
                                                    .map(|index| index + 1)
                                                    .unwrap_or(0)
                                            })
                                    })
                            })
                            .unwrap_or_else(|| {
                                self.tool_calls.keys().next_back().copied().unwrap_or(0)
                            });
                        let entry = self.tool_calls.entry(index).or_default();
                        if let Some(id) = tool_call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            && entry.id.is_empty()
                        {
                            entry.id = id.to_string();
                        }
                        if let Some(function) = tool_call.get("function") {
                            if let Some(name) = function
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|name| !name.is_empty())
                            {
                                if entry.name.is_empty() {
                                    entry.name = name.to_string();
                                } else if entry.name.ends_with(name) {
                                    // Repeated full name in later chunks.
                                } else if name.starts_with(&entry.name) {
                                    entry.name = name.to_string();
                                } else {
                                    entry.name.push_str(name);
                                }
                            }
                            if let Some(arguments) =
                                function.get("arguments").and_then(Value::as_str)
                            {
                                self.argument_chars += arguments.chars().count();
                                entry.arguments.push_str(arguments);
                            }
                        }
                    }
                }
            }

            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty())
            {
                self.finish_reason = Some(reason.to_string());
            }
        }

        out
    }

    /// Close any open blocks, emit buffered tool_use blocks, then finish the
    /// Anthropic message. Safe to call once; later calls return empty text.
    pub fn finish(&mut self) -> String {
        if self.finished {
            return String::new();
        }
        self.finished = true;
        let mut out = String::new();
        if !self.started {
            out.push_str(&self.start_event());
        }
        if self.text_open {
            out.push_str(&sse(
                "content_block_stop",
                json!({
                    "type": "content_block_stop",
                    "index": self.next_index - 1
                }),
            ));
            self.text_open = false;
        }

        let tool_indices: Vec<u64> = self.tool_calls.keys().copied().collect();
        let has_tools = !tool_indices.is_empty();
        for tool_index in tool_indices {
            let tool = &self.tool_calls[&tool_index];
            let index = self.next_index;
            self.next_index += 1;
            let id = if tool.id.is_empty() {
                format!("toolu_{}", uuid::Uuid::new_v4().simple())
            } else {
                tool.id.clone()
            };
            let name = if tool.name.is_empty() {
                "tool"
            } else {
                &tool.name
            };
            out.push_str(&sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": {}
                    }
                }),
            ));
            out.push_str(&sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": normalize_tool_arguments(&tool.arguments)
                    }
                }),
            ));
            out.push_str(&sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": index }),
            ));
        }

        // Anthropic always expects at least one content block in a message.
        if self.next_index == 0 {
            out.push_str(&sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "text", "text": "" }
                }),
            ));
            out.push_str(&sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": 0 }),
            ));
        }

        let stop = stop_reason(self.finish_reason.as_deref(), has_tools);
        let output_tokens = if self.output_tokens > 0 {
            self.output_tokens
        } else {
            let chars = self.text_chars + self.argument_chars;
            (chars / 4).max(1) as u64
        };
        out.push_str(&sse(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop, "stop_sequence": Value::Null },
                "usage": {
                    "input_tokens": self.input_tokens,
                    "output_tokens": output_tokens
                }
            }),
        ));
        out.push_str(&sse("message_stop", json!({ "type": "message_stop" })));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_types(sse: &str) -> Vec<&str> {
        sse.lines()
            .filter_map(|line| line.strip_prefix("event: "))
            .collect()
    }

    #[test]
    fn converts_system_tools_and_tool_roundtrip() {
        let anthropic = json!({
            "model": "particle",
            "max_tokens": 256,
            "system": [{ "type": "text", "text": "You are helpful." }],
            "messages": [
                { "role": "user", "content": "Weather in Paris?" },
                { "role": "assistant", "content": [
                    { "type": "text", "text": "Checking." },
                    { "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": { "city": "Paris" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": "Sunny, 22 C" },
                    { "type": "text", "text": "And tomorrow?" }
                ]}
            ],
            "tools": [{
                "name": "get_weather",
                "description": "Weather lookup",
                "input_schema": { "type": "object", "properties": { "city": { "type": "string" } } }
            }],
            "tool_choice": { "type": "auto" },
            "stop_sequences": ["STOP"]
        });

        let openai = anthropic_request_to_openai(&anthropic).unwrap();
        assert_eq!(openai["messages"][0]["role"], "system");
        assert_eq!(openai["messages"][0]["content"], "You are helpful.");
        assert_eq!(
            openai["messages"][2]["tool_calls"][0]["function"]["name"],
            "get_weather"
        );
        assert_eq!(
            openai["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{\"city\":\"Paris\"}"
        );
        assert_eq!(openai["messages"][3]["role"], "tool");
        assert_eq!(openai["messages"][3]["tool_call_id"], "toolu_1");
        assert_eq!(openai["messages"][4]["role"], "user");
        assert_eq!(openai["messages"][4]["content"], "And tomorrow?");
        assert_eq!(openai["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(
            openai["tools"][0]["function"]["parameters"]["type"],
            "object"
        );
        assert_eq!(openai["stop"], json!(["STOP"]));
        assert_eq!(openai["tool_choice"], "auto");
    }

    #[test]
    fn converts_images_to_openai_content_arrays() {
        let anthropic = json!({
            "model": "particle",
            "messages": [{ "role": "user", "content": [
                { "type": "text", "text": "What is this?" },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } }
            ]}]
        });
        let openai = anthropic_request_to_openai(&anthropic).unwrap();
        assert_eq!(openai["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            openai["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
    }

    #[test]
    fn maps_tool_choice_variants() {
        let request = |choice: Value| {
            json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "hi" }],
                "tool_choice": choice
            })
        };
        assert_eq!(
            anthropic_request_to_openai(&request(json!({"type":"any"}))).unwrap()["tool_choice"],
            "required"
        );
        assert_eq!(
            anthropic_request_to_openai(&request(json!({"type":"none"}))).unwrap()["tool_choice"],
            "none"
        );
        assert_eq!(
            anthropic_request_to_openai(&request(json!({"type":"tool","name":"lookup"}))).unwrap()
                ["tool_choice"],
            json!({"type":"function","function":{"name":"lookup"}})
        );
    }

    #[test]
    fn nonstream_response_has_anthropic_shape() {
        let response = json!({
            "id": "chatcmpl-1",
            "model": "particle",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Hello",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "lookup", "arguments": "{\"q\":1}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": { "prompt_tokens": 4, "completion_tokens": 7 }
        });
        let anthropic = openai_response_to_anthropic(&response, "particle").unwrap();
        assert_eq!(anthropic["type"], "message");
        assert_eq!(anthropic["role"], "assistant");
        assert_eq!(anthropic["content"][0]["type"], "text");
        assert_eq!(anthropic["content"][1]["type"], "tool_use");
        assert_eq!(anthropic["content"][1]["input"]["q"], 1);
        assert_eq!(anthropic["stop_reason"], "tool_use");
        assert_eq!(anthropic["usage"]["input_tokens"], 4);
        assert_eq!(anthropic["usage"]["output_tokens"], 7);
        assert!(anthropic["id"].as_str().unwrap().starts_with("msg_"));
    }

    #[test]
    fn streaming_text_becomes_anthropic_events() {
        let mut stream = AnthropicStream::new("particle".into(), 10);
        let start = stream.start_event();
        assert_eq!(event_types(&start), vec!["message_start"]);

        let first = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "content": "Hel" }, "finish_reason": null }]
        }));
        let second = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "content": "lo" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        }));
        let end = stream.finish();
        let combined = format!("{first}{second}{end}");
        let types = event_types(&combined);
        assert_eq!(
            types,
            vec![
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert!(combined.contains("\"stop_reason\":\"end_turn\""));
        assert!(combined.contains("\"output_tokens\":2"));
        assert!(combined.contains("\"input_tokens\":10"));
    }

    #[test]
    fn streaming_tool_calls_are_buffered_into_tool_use_blocks() {
        let mut stream = AnthropicStream::new("particle".into(), 5);
        let start = stream.start_event();
        let first = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "id": "call_1", "function": { "name": "get_weather", "arguments": "" }
            }]}}]
        }));
        let second = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "function": { "arguments": "{\"city\":\"Paris\"}" }
            }]}}]
        }));
        let third = stream.handle_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }));
        let end = stream.finish();
        let combined = format!("{start}{first}{second}{third}{end}");
        let types = event_types(&combined);
        assert_eq!(
            types,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert!(combined.contains("\"type\":\"tool_use\""));
        assert!(combined.contains("\"name\":\"get_weather\""));
        assert!(combined.contains("\"partial_json\":\"{\\\"city\\\":\\\"Paris\\\"}\""));
        assert!(combined.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn stream_error_event_is_forwarded_as_anthropic_error() {
        let mut stream = AnthropicStream::new("particle".into(), 5);
        let _ = stream.start_event();
        let out = stream.handle_chunk(&json!({ "error": { "message": "upstream fell over" } }));
        let types = event_types(&out);
        assert_eq!(types, vec!["error"]);
        assert!(out.contains("upstream fell over"));
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn tool_call_without_arguments_streams_a_valid_empty_object() {
        let mut stream = AnthropicStream::new("particle".into(), 5);
        let _ = stream.start_event();
        let _ = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{
                "index": 0,
                "id": "call_1",
                "function": { "name": "EnterPlanMode", "arguments": "" }
            }]}}]
        }));
        let _ = stream.handle_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }));
        let out = stream.finish();
        assert!(out.contains("\"partial_json\":\"{}\""));
        assert!(out.contains("\"name\":\"EnterPlanMode\""));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn parallel_tool_calls_without_index_separate_by_id() {
        let mut stream = AnthropicStream::new("particle".into(), 5);
        let _ = stream.start_event();
        let _ = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{
                "id": "call_a", "function": { "name": "first", "arguments": "{\"n\":1}" }
            }]}}]
        }));
        let _ = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{
                "id": "call_b", "function": { "name": "second", "arguments": "{\"n\":2}" }
            }]}}]
        }));
        let _ = stream.handle_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }));
        let out = stream.finish();
        assert!(out.contains("\"name\":\"first\""));
        assert!(out.contains("\"name\":\"second\""));
        assert!(out.contains("{\\\"n\\\":1}"));
        assert!(out.contains("{\\\"n\\\":2}"));
    }

    #[test]
    fn null_error_field_does_not_abort_the_stream() {
        let mut stream = AnthropicStream::new("particle".into(), 5);
        let _ = stream.start_event();
        let out = stream.handle_chunk(&json!({
            "choices": [{ "delta": { "content": "still here" }, "finish_reason": "stop" }],
            "error": null
        }));
        let end = stream.finish();
        let combined = format!("{out}{end}");
        assert!(!combined.contains("event: error"));
        assert!(combined.contains("still here"));
        assert!(combined.contains("event: message_stop"));
    }

    #[test]
    fn image_base64_does_not_inflate_the_input_estimate() {
        let request = json!({
            "model": "particle",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "A".repeat(20_000)
                    }
                }]
            }]
        });
        assert!(estimate_input_tokens(&request) < 100);
    }

    #[test]
    fn streaming_requests_upstream_usage() {
        let request = json!({
            "model": "particle",
            "stream": true,
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let openai = anthropic_request_to_openai(&request).unwrap();
        assert_eq!(openai["stream"], true);
        assert_eq!(openai["stream_options"]["include_usage"], true);
    }
}
