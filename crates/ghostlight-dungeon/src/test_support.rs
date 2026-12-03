//! Test support the API tests, the live runtime check and the playtest
//! harness share: a counting port that keeps usage per model, and the one
//! assembly of an `AppState` with signed-in test sessions.

use crate::{
    app_session::AppSessionOwner,
    begin::{Scale, Vaults},
    catalog::Catalog,
    heimdall::{HeimdallPort, VerifiedSessionAdmission},
    runtime::AppState,
    timelines::Timelines,
};
/// The one neutral model id every test lane runs on: ids are opaque exact
/// strings, so no fixture names a provider or tier.
pub(crate) const TEST_LANE_MODEL: &str = "test/lane-a";

use chrono::Utc;
use ghostlight::{
    InferenceFault, InferenceOutput, InferencePort, InferenceRequest, PreparedInference,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex as StdMutex},
};
use tokio::sync::{Mutex, mpsc};

/// What one model was asked and what the provider says it spent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelUsage {
    pub(crate) calls: u64,
    pub(crate) prompt: u64,
    pub(crate) cached_prompt: u64,
    pub(crate) completion: u64,
}

/// Counts every call and the usage the connector reports, per model, around
/// the real port.
pub(crate) struct CountingPort {
    inner: Arc<dyn InferencePort>,
    usage: StdMutex<BTreeMap<String, ModelUsage>>,
}

impl CountingPort {
    pub(crate) fn new(inner: Arc<dyn InferencePort>) -> Arc<Self> {
        Arc::new(Self { inner, usage: StdMutex::new(BTreeMap::new()) })
    }

    pub(crate) fn by_model(&self) -> BTreeMap<String, ModelUsage> {
        self.usage.lock().unwrap().clone()
    }

    pub(crate) fn totals(&self) -> ModelUsage {
        self.by_model().values().fold(ModelUsage::default(), |sum, each| ModelUsage {
            calls: sum.calls + each.calls,
            prompt: sum.prompt + each.prompt,
            cached_prompt: sum.cached_prompt + each.cached_prompt,
            completion: sum.completion + each.completion,
        })
    }
}

/// The model a prepared request names: the `model` key wherever the request's
/// serialization keeps it, including inside a string that holds JSON.
fn model_of(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => map
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| map.values().find_map(model_of)),
        Value::Array(items) => items.iter().find_map(model_of),
        Value::String(text) if text.starts_with('{') => {
            serde_json::from_str::<Value>(text).ok().and_then(|inner| model_of(&inner))
        }
        _ => None,
    }
}

#[async_trait::async_trait]
impl InferencePort for CountingPort {
    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
        self.inner.prepare(request)
    }

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
        let model = serde_json::to_value(&request)
            .ok()
            .and_then(|seen| model_of(&seen))
            .unwrap_or_else(|| "unknown".into());
        let output = self.inner.infer(request).await?;
        let usage = output.usage();
        let mut table = self.usage.lock().unwrap();
        let row = table.entry(model).or_default();
        row.calls += 1;
        if let Some(usage) = usage {
            row.prompt += usage.prompt;
            row.cached_prompt += usage.cached_prompt.unwrap_or(0);
            row.completion += usage.completion;
        }
        Ok(output)
    }
}

/// An `AppState` over the given pieces with one signed-in session per entry of
/// `accounts` (the same account twice is the same player on two devices), the
/// session cookies in order, and the receiver of the fatal signals. Session
/// custody lives under `directory`.
pub(crate) fn assemble(
    directory: &Path,
    catalog: Arc<Mutex<Catalog>>,
    timelines: Arc<Timelines>,
    scale: Arc<Scale>,
    vaults: Arc<dyn Vaults>,
    heimdall: Arc<dyn HeimdallPort>,
    accounts: &[&str],
) -> (AppState, Vec<String>, mpsc::UnboundedReceiver<String>) {
    let key = directory.join("session.key");
    std::fs::write(&key, [17_u8; 32]).unwrap();
    let mut sessions =
        AppSessionOwner::open(directory.join("service/app-sessions-v2.cc"), &key).unwrap();
    let cookies = accounts
        .iter()
        .enumerate()
        .map(|(index, account)| {
            sessions
                .create_session(VerifiedSessionAdmission::fixture(
                    *account,
                    format!("heimdall-session-{index}"),
                    1,
                    Utc::now() + chrono::Duration::hours(1),
                    Utc::now() + chrono::Duration::days(1),
                    "fixture-refresh",
                ))
                .unwrap()
        })
        .collect();
    let (fatal, fatal_events) = mpsc::unbounded_channel();
    let state = AppState {
        catalog,
        timelines,
        vaults,
        scale,
        sessions: Arc::new(Mutex::new(sessions)),
        heimdall,
        auth: Arc::default(),
        runtime_id: "ghostlight-test".into(),
        runtime_health: None,
        fatal,
    };
    (state, cookies, fatal_events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::play::tests::ScriptedPort;

    #[test]
    fn a_prepared_request_names_its_model() {
        let port = ScriptedPort::new(vec![]);
        let request = InferenceRequest::play(
            ghostlight::CommandId::new(),
            0,
            TEST_LANE_MODEL,
            "be brief",
            vec![],
            vec![],
            100,
        )
        .unwrap();
        let prepared = port.prepare(request).unwrap();
        let seen = serde_json::to_value(&prepared).unwrap();
        assert_eq!(model_of(&seen).as_deref(), Some(TEST_LANE_MODEL));
    }
}
