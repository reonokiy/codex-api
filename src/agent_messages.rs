//! Keeps multi-agent messages in plain text. Sign in with ChatGPT refuses an
//! encrypted `agent_message`, and Codex puts one in the history of an agent
//! whenever another writes to it.
//!
//! The encryption comes from the request: Codex marks the `message` parameter of
//! its agent tools `encrypted`, and the model's arguments come back encrypted.
//! Without the mark they come back as text. The API refuses the tools without it
//! in their own namespace, `collaboration`, so upstream they get another one.
use serde_json::{Value, json};

/// The namespace whose tools the API checks against its own schema.
const RESERVED: &str = "collaboration";
const PLAIN: &str = "subagents";
const TOOLS: [&str; 3] = ["spawn_agent", "send_message", "followup_task"];

/// What [`make_plain`] did to a request.
#[derive(Default)]
pub(crate) struct Plain {
    pub changed: bool,
    /// The response names the tools by [`PLAIN`] and needs [`restore`].
    pub renamed: bool,
    /// The history has encrypted arguments. The model can only read those while
    /// the parameter is marked, so the tools stay as they are.
    pub encrypted: bool,
}

/// Whether a body names anything [`make_plain`] may change. Most name none, and
/// then there is nothing to parse.
pub(crate) fn may_be_encrypted(body: &str) -> bool {
    ["\"encrypted\"", "\"collaboration\"", "\"agent_message\""]
        .iter()
        .any(|name| body.contains(name))
}

/// Asks for the arguments of the agent tools in plain text, and marks messages
/// that already are as text. `encrypted` tells of an earlier part of the
/// conversation that `body` only refers to.
pub(crate) fn make_plain(body: &mut Value, encrypted: bool) -> Plain {
    let mut plain = Plain {
        encrypted,
        ..Default::default()
    };
    let mut items: Vec<&mut Value> = Vec::new();
    let mut tools = None;
    for (key, value) in body.as_object_mut().into_iter().flatten() {
        match (key.as_str(), value) {
            ("input", Value::Array(input)) => items.extend(input),
            ("tools", value) => tools = Some(value),
            _ => {}
        }
    }
    for item in &mut items {
        plain.changed |= mark_text(item);
        plain.encrypted |= has_encrypted_arguments(item);
    }
    if plain.encrypted {
        return plain;
    }
    if let Some(tools) = tools {
        plain_tools(tools, &mut plain);
    }
    for item in items {
        match item["type"].as_str() {
            Some("additional_tools" | "tool_search_output") => {
                if let Some(tools) = item.get_mut("tools") {
                    plain_tools(tools, &mut plain);
                }
            }
            Some("function_call") if item["namespace"] == RESERVED => {
                item["namespace"] = PLAIN.into();
                plain.renamed = true;
            }
            // Codex tells the model how to address the tools.
            Some("message") if item["role"] == "developer" => {
                for part in content(item) {
                    let address = format!("functions.{RESERVED}.");
                    if let Some(text) = part["text"].as_str().filter(|t| t.contains(&address)) {
                        part["text"] = text
                            .replace(&address, &format!("functions.{PLAIN}."))
                            .into();
                        plain.changed = true;
                    }
                }
            }
            _ => {}
        }
    }
    plain.changed |= plain.renamed;
    plain
}

/// Gives the tool calls in an upstream event the namespace the client knows, and
/// tells it that their arguments are not encrypted. Returns whether it changed.
pub(crate) fn restore(event: &mut Value) -> bool {
    let mut changed = false;
    let mut restore = |item: &mut Value| {
        if item["type"] == "function_call" && item["namespace"] == PLAIN {
            item["namespace"] = RESERVED.into();
            if is_agent_tool(item) {
                item["encrypted_function_args"] = json!([]);
            }
            changed = true;
        }
    };
    if let Some(item) = event.get_mut("item") {
        restore(item);
    }
    if let Some(Value::Array(output)) = event.pointer_mut("/response/output") {
        output.iter_mut().for_each(restore);
    }
    changed
}

fn is_agent_tool(tool: &Value) -> bool {
    tool["name"]
        .as_str()
        .is_some_and(|name| TOOLS.contains(&name))
}

/// Upstream encrypts to Fernet tokens, which all begin with the same version and
/// zero bytes.
const ENCRYPTED: &str = "gAAAAA";

fn has_encrypted_arguments(item: &Value) -> bool {
    item["type"] == "function_call"
        && is_agent_tool(item)
        && item["arguments"]
            .as_str()
            .is_some_and(|arguments| arguments.contains(&format!("\"{ENCRYPTED}")))
}

fn content(item: &mut Value) -> impl Iterator<Item = &mut Value> {
    let content = item.get_mut("content").and_then(Value::as_array_mut);
    content.into_iter().flatten()
}

/// A client that gave the tools a namespace of its own takes every message for
/// encrypted, and sends the text as `encrypted_content`.
fn mark_text(item: &mut Value) -> bool {
    if item["type"] != "agent_message" {
        return false;
    }
    let mut changed = false;
    for part in content(item) {
        if part["type"] == "encrypted_content"
            && let Some(text) = part["encrypted_content"].as_str()
            && !text.starts_with(ENCRYPTED)
        {
            *part = json!({"type":"input_text","text":text});
            changed = true;
        }
    }
    changed
}

fn plain_tools(tools: &mut Value, plain: &mut Plain) {
    for tool in tools.as_array_mut().into_iter().flatten() {
        if tool["type"] == "namespace" {
            if tool["name"] == RESERVED {
                tool["name"] = PLAIN.into();
                plain.renamed = true;
            }
            if let Some(tools) = tool.get_mut("tools") {
                plain_tools(tools, plain);
            }
        } else if is_agent_tool(tool)
            && let Some(Value::Object(parameters)) = tool.pointer_mut("/parameters/properties")
        {
            for parameter in parameters.values_mut().filter_map(Value::as_object_mut) {
                plain.changed |= parameter.remove("encrypted").is_some();
            }
        }
    }
}
