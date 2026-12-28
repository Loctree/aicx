//! Requests to the configured judge: one probability per named yes/no question
//! on Systemone, one JSON object on the chat-style protocols.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::config::{Endpoint, Protocol};
use super::http;

pub(super) type Questions = BTreeMap<String, String>;

/// Run one yes/no batch on a Systemone endpoint. Its reply has to name exactly
/// the questions asked and the model configured.
pub(super) async fn probabilities(
    endpoint: &Endpoint,
    state: String,
    questions: &Questions,
) -> Result<HashMap<String, f64>> {
    #[derive(Deserialize)]
    struct ScoredAnswer {
        #[serde(rename = "type")]
        kind: String,
        noul: f64,
    }
    #[derive(Deserialize)]
    struct Reply {
        model: String,
        answers: HashMap<String, ScoredAnswer>,
    }

    let asked: Map<_, _> = questions
        .iter()
        .map(|(name, text)| (name.clone(), json!({"type": "noul", "instructions": text})))
        .collect();
    let reply: Reply = http::post(
        endpoint,
        &json!({"model": endpoint.model, "state": state, "questions": asked}),
    )
    .await?;
    ensure!(
        reply.model == endpoint.model,
        "decision endpoint returned a different model"
    );
    ensure!(
        reply.answers.len() == questions.len(),
        "decision endpoint returned unexpected answer keys"
    );
    questions
        .keys()
        .map(|name| {
            reply
                .answers
                .get(name)
                .filter(|answer| answer.kind == "noul" && (0.0..=1.0).contains(&answer.noul))
                .map(|answer| (name.clone(), answer.noul))
                .ok_or_else(|| {
                    anyhow!("decision endpoint returned a missing or invalid probability")
                })
        })
        .collect()
}

/// Ask a chat-style endpoint for one JSON object and return its text.
pub(super) async fn complete(
    endpoint: &Endpoint,
    instructions: &str,
    input: String,
) -> Result<String> {
    let payload = match endpoint.protocol {
        Protocol::Responses => json!({
            "model": endpoint.model, "input": [
                {"role": "system", "content": [{"type": "input_text", "text": instructions}]},
                {"role": "user", "content": [{"type": "input_text", "text": input}]}
            ], "text": {"format": {"type": "json_object"}}, "max_output_tokens": endpoint.max_output_tokens,
            "stream": false
        }),
        Protocol::ChatCompletions => json!({
            "model": endpoint.model, "messages": [
                {"role": "system", "content": instructions}, {"role": "user", "content": input}
            ], "temperature": 0, "response_format": {"type": "json_object"}, "max_tokens": endpoint.max_output_tokens,
            "stream": false
        }),
        Protocol::Systemone => anyhow::bail!("this protocol answers yes/no questions only"),
    };
    let response: Value = http::post(endpoint, &payload).await?;
    assistant_text(&response, endpoint.protocol)
        .ok_or_else(|| anyhow!("decision response has no assistant text"))
}

fn assistant_text(response: &Value, protocol: Protocol) -> Option<String> {
    match protocol {
        Protocol::Responses => {
            let mut text = String::new();
            for item in response.get("output")?.as_array()? {
                if item["type"] == "message" && item["role"] == "assistant" {
                    for part in item["content"].as_array()? {
                        if matches!(
                            part.get("type").and_then(Value::as_str),
                            None | Some("output_text" | "text")
                        ) {
                            text.push_str(part["text"].as_str()?);
                        }
                    }
                }
            }
            (!text.is_empty()).then_some(text)
        }
        Protocol::ChatCompletions => {
            let message = response.pointer("/choices/0/message")?;
            if message.get("role").is_some_and(|role| role != "assistant") {
                return None;
            }
            message.get("content")?.as_str().map(str::to_owned)
        }
        Protocol::Systemone => None,
    }
}
