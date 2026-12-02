//! The same three shapes through model-connector's ConnectorClient (edf2f8e),
//! to show what a client bump would send, plus one forced tool_choice on sonnet.
use model_connector::*;
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn key() -> String {
    let dir = std::env::var("CREDENTIALS_DIRECTORY").expect("no CREDENTIALS_DIRECTORY");
    let raw = std::fs::read_to_string(format!("{dir}/connector-key")).expect("key");
    raw.trim_end_matches(['\r', '\n']).to_owned()
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn run(client: &ConnectorClient, label: &str, model: &str, shape: impl Fn(&mut ProviderRequest)) {
    let id = format!("probe-model-{label}-{}", now());
    let mut req = ProviderRequest::new(&id, format!("{id}-c"), model, "Answer briefly.", 300);
    req.input = vec![InputItem::UserText { text: "Say the word ok.".into() }];
    req.reasoning_effort = Some(ReasoningEffort::Low);
    shape(&mut req);
    let digest = provider_request_sha256(&req).expect("digest");
    let _ = Sha256::digest(id.as_bytes());
    let inv = TransportInvocation::new("ghostlight", now() + 120_000, digest, req).expect("invocation");
    print!("[model/{label}] ");
    match client.execute(&inv) {
        Err(e) => println!("CLIENT ERROR variant={e:?}"),
        Ok(r) => match r.disposition {
            TransportDisposition::Refused(x) => println!("REFUSED {x:?}"),
            TransportDisposition::Transported { events, receipt } => {
                let kinds: Vec<String> = events.iter().map(|e| match &e.payload {
                    TransportEventPayload::TextDelta { text } => format!("text({}b)", text.len()),
                    TransportEventPayload::ToolCall { name, .. } => format!("tool_call({name})"),
                    TransportEventPayload::ReasoningState { .. } => "reasoning_state".into(),
                }).collect();
                println!("TRANSPORTED events={kinds:?} provider={} outcome={:?}", receipt.provider, receipt.outcome)
            }
        },
    }
}

fn main() {
    let endpoint = "127.0.0.1:4110".parse().unwrap();
    let client = ConnectorClient::new(endpoint, key(), frame_bytes_for_payload(1 << 20), Some(Duration::from_secs(90))).expect("client");
    run(&client, "plain", "claude-haiku-5-5", |_| {});
    run(&client, "tool-parallel", "claude-haiku-5-5", |r| {
        r.tools = vec![ToolDefinition {
            name: "note".into(),
            description: "Record a note.".into(),
            parameters_json: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#.into(),
        }];
        r.parallel_tool_calls = true;
        r.input = vec![InputItem::UserText { text: "Call the note tool with text ok.".into() }];
    });
    run(&client, "schema", "claude-haiku-5-5", |r| {
        r.output_schema_json = Some(r#"{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}"#.into());
    });
    run(&client, "forced-tool-sonnet", "claude-sonnet-5-5", |r| {
        r.tools = vec![ToolDefinition {
            name: "note".into(),
            description: "Record a note.".into(),
            parameters_json: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#.into(),
        }];
        r.tool_choice = ToolChoice::Required;
    });
    run(&client, "gl-model-name", "claude-opus-5", |_| {});
}
