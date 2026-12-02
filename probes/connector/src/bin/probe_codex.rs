//! Drives Ghostlight's lane client (codex-connector at the pinned rev) at the
//! claude-connector, shaped exactly as Ghostlight's controllers.rs shapes it.
use codex_connector::*;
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

fn run(client: &CodexConnectorClient, label: &str, model: &str, shape: impl Fn(&mut CodexProviderRequest)) {
    let id = format!("probe-codex-{label}-{}", now());
    let mut req = CodexProviderRequest::new(&id, format!("{id}-c"), model, "Answer briefly.");
    req.input = vec![CodexInputItem::UserText { text: "Say the word ok.".into() }];
    req.reasoning_effort = Some("low".into()); // controllers.rs:6660
    req.max_output_tokens = Some(300);
    shape(&mut req);
    let inv = CodexTransportInvocation::new("ghostlight", now() + 120_000, Sha256::digest(id.as_bytes()).into(), req)
        .expect("invocation");
    print!("[codex/{label}] ");
    match client.execute(&inv) {
        Err(e) => println!("CLIENT ERROR variant={e:?}"),
        Ok(r) => match r.disposition {
            CodexTransportDisposition::Refused(x) => println!("REFUSED {x:?}"),
            CodexTransportDisposition::Transported { events, receipt } => {
                println!("TRANSPORTED events={} outcome={:?}", events.len(), receipt.outcome)
            }
        },
    }
}

fn main() {
    let endpoint = "127.0.0.1:4110".parse().unwrap();
    // 1_052_672 and 900 s are Ghostlight's MAX_CONNECTOR_FRAME_BYTES / RESPONSE_TIMEOUT.
    let client = CodexConnectorClient::new(endpoint, key(), 1_052_672, Some(Duration::from_secs(60))).expect("client");
    run(&client, "plain", "claude-haiku-5-5", |_| {});
    run(&client, "tool-parallel", "claude-haiku-5-5", |r| {
        r.tools = vec![CodexToolDefinition {
            name: "note".into(),
            description: "Record a note.".into(),
            parameters_json: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#.into(),
        }];
        r.parallel_tool_calls = true; // controllers.rs:6265
    });
    run(&client, "schema", "claude-haiku-5-5", |r| {
        r.output_format_name = Some("ok_reply".into());
        r.output_schema_json = Some(r#"{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}"#.into());
    });
}
