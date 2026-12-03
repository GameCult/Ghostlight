//! Prefix-based routing across the configured inference transports.
//!
//! `RoutedInferencePort` routes each model identifier to the longest matching
//! claimed prefix (`local/`, `hosted/`, etc.) and falls back to the connector
//! when no configured prefix claims the model.

use super::controllers::{
    InferenceFault, InferenceOutput, InferencePort, InferenceRequest, PreparedInference,
    ToolResultOracle,
};
use async_trait::async_trait;
use std::sync::Arc;

/// Which port a lane uses is which model it is configured with. The config
/// already gates cognition by model name and deliberately refuses a mode flag,
/// so the transport is bound where the model is named and nowhere else.
pub(super) struct RoutedInferencePort {
    connector: Option<Arc<dyn InferencePort>>,
    /// The OpenAI-compatible ports (the loopback one and the hosted one), each
    /// with its own claimed prefix carried beside it, so `route` can compare
    /// lengths without a parallel field per port to keep in sync.
    claims: Vec<(String, Arc<dyn InferencePort>)>,
}

impl RoutedInferencePort {
    pub(super) fn new(
        connector: Option<Arc<dyn InferencePort>>,
        claims: Vec<(String, Arc<dyn InferencePort>)>,
    ) -> Self {
        Self { connector, claims }
    }

    /// The model name carries the transport. When more than one prefix matches,
    /// the longest claim wins. Any model no configured prefix claims falls to
    /// the connector, or routes nowhere when no connector is bound.
    pub(super) fn route(&self, model: &str) -> Option<&Arc<dyn InferencePort>> {
        if let Some((_, port)) = self
            .claims
            .iter()
            .filter(|(prefix, _)| model.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
        {
            return Some(port);
        }
        self.connector.as_ref()
    }
}

#[async_trait]
impl InferencePort for RoutedInferencePort {
    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
        let model = request.provider_model().to_owned();
        match self.route(&model) {
            Some(port) => port.prepare(request),
            None => Err(InferenceFault::integrity_violation(
                "no configured inference backend claims the requested model",
            )),
        }
    }

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
        let model = request.invocation.request.model.clone();
        match self.route(&model) {
            Some(port) => port.infer(request).await,
            None => Err(InferenceFault::integrity_violation(
                "no configured inference backend claims the requested model",
            )),
        }
    }

    fn lend_tool_results(&self, prepared: &PreparedInference, oracle: Box<dyn ToolResultOracle>) {
        if let Some(port) = self.route(&prepared.invocation.request.model) {
            port.lend_tool_results(prepared, oracle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandId;
    use crate::controllers::{
        ConnectorBinding, ControllerModels, ControllerOpenError, InferencePurpose, RequestShape,
        open_inference, tool_request, unix_ms,
    };
    use crate::local_inference::{
        DEFAULT_HOSTED_MODEL_PREFIX, DEFAULT_LOCAL_MODEL_PREFIX, HostedBinding, LocalBinding,
    };
    use model_connector::{InputItem, ToolDefinition};

    const TEST_RUNTIME: &str = "ghostlight-routed-test";
    const TEST_MODEL: &str = "claude-opus-5-5";

    struct StubPort;

    #[async_trait]
    impl InferencePort for StubPort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare(TEST_RUNTIME, unix_ms().saturating_add(60_000), request)
        }

        async fn infer(&self, _request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
            Err(InferenceFault::integrity_violation("stub port"))
        }
    }

    fn prose_request(prompt: &str) -> InferenceRequest {
        tool_request(
            CommandId::new(),
            0,
            InferencePurpose::Persona,
            TEST_MODEL,
            "Respond only in natural prose.",
            vec![InputItem::UserText {
                text: prompt.into(),
            }],
            Vec::<ToolDefinition>::new(),
            RequestShape {
                max_output_tokens: 1_200,
                parallel_tool_calls: false,
            },
        )
        .expect("the prose request builds")
    }

    fn models(model: &str) -> ControllerModels {
        ControllerModels {
            projector: model.into(),
            persona: model.into(),
            interpreter: model.into(),
            operational_agent: model.into(),
            elaborator: model.into(),
        }
    }

    #[test]
    fn open_inference_routes_connector_local_hosted_only() {
        let directory = tempfile::tempdir().unwrap();
        let connector_key = directory.path().join("connector.key");
        let hosted_key = directory.path().join("hosted.key");
        std::fs::write(&connector_key, "connector-test-key").unwrap();
        std::fs::write(&hosted_key, "hosted-test-key").unwrap();

        let connector = ConnectorBinding {
            endpoint: "127.0.0.1:9".parse().unwrap(),
            key_path: connector_key,
            caller_runtime_id: TEST_RUNTIME.into(),
        };
        let local = LocalBinding {
            endpoint: "127.0.0.1:9".parse().unwrap(),
            model_prefix: DEFAULT_LOCAL_MODEL_PREFIX.into(),
            caller_runtime_id: TEST_RUNTIME.into(),
        };
        let hosted = HostedBinding {
            base_url: "https://api.example.test".into(),
            key_path: hosted_key.clone(),
            model_prefix: DEFAULT_HOSTED_MODEL_PREFIX.into(),
            caller_runtime_id: TEST_RUNTIME.into(),
        };

        assert!(
            open_inference(
                Some(connector),
                Some(local),
                Some(hosted),
                &["claude-opus-5-5", "local/llama-8b", "hosted/deepseek-chat"],
            )
            .is_ok()
        );

        let connector_port = Arc::new(StubPort) as Arc<dyn InferencePort>;
        let local_port = Arc::new(StubPort) as Arc<dyn InferencePort>;
        let hosted_port = Arc::new(StubPort) as Arc<dyn InferencePort>;
        let routed = RoutedInferencePort::new(
            Some(Arc::clone(&connector_port)),
            vec![
                (DEFAULT_LOCAL_MODEL_PREFIX.to_owned(), Arc::clone(&local_port)),
                (DEFAULT_HOSTED_MODEL_PREFIX.to_owned(), Arc::clone(&hosted_port)),
            ],
        );
        assert!(Arc::ptr_eq(
            routed.route("claude-opus-5-5").unwrap(),
            &connector_port
        ));
        assert!(Arc::ptr_eq(
            routed.route("local/llama-8b").unwrap(),
            &local_port
        ));
        assert!(Arc::ptr_eq(
            routed.route("hosted/deepseek-chat").unwrap(),
            &hosted_port
        ));

        let clashing_local = LocalBinding {
            endpoint: "127.0.0.1:9".parse().unwrap(),
            model_prefix: "shared/".into(),
            caller_runtime_id: TEST_RUNTIME.into(),
        };
        let clashing_hosted = HostedBinding {
            base_url: "https://api.example.test".into(),
            key_path: hosted_key,
            model_prefix: "shared/".into(),
            caller_runtime_id: TEST_RUNTIME.into(),
        };
        assert!(matches!(
            open_inference(None, Some(clashing_local), Some(clashing_hosted), &["shared/x"]),
            Err(ControllerOpenError::SharedModelPrefix { prefix }) if prefix == "shared/"
        ));
    }

    /// Spec test 12.
    #[test]
    fn a_model_prefix_routes_a_lane_to_its_port() {
        let claimed = Arc::new(StubPort) as Arc<dyn InferencePort>;
        let connector = Arc::new(StubPort) as Arc<dyn InferencePort>;
        let routed = RoutedInferencePort::new(
            Some(Arc::clone(&connector)),
            vec![("local/".to_owned(), Arc::clone(&claimed))],
        );
        assert!(Arc::ptr_eq(
            routed.route("local/llama-8b").unwrap(),
            &claimed
        ));
        assert!(Arc::ptr_eq(
            routed.route("claude-opus-5-5").unwrap(),
            &connector
        ));
        assert!(Arc::ptr_eq(
            routed.route("gpt-5.6-terra").unwrap(),
            &connector
        ));
    }

    /// Spec test 13.
    #[test]
    fn an_unroutable_model_fails_at_open() {
        let directory = tempfile::tempdir().unwrap();
        let key = directory.path().join("controller.key");
        std::fs::write(&key, "routed-port-test-key").unwrap();
        let connector = || ConnectorBinding {
            endpoint: "127.0.0.1:9".parse().unwrap(),
            key_path: key.clone(),
            caller_runtime_id: TEST_RUNTIME.into(),
        };
        let local = || LocalBinding {
            endpoint: "127.0.0.1:9".parse().unwrap(),
            model_prefix: DEFAULT_LOCAL_MODEL_PREFIX.into(),
            caller_runtime_id: TEST_RUNTIME.into(),
        };

        assert!(matches!(
            open_inference(None, Some(local()), None, &models("gpt-5.6-terra").each()),
            Err(ControllerOpenError::UnroutableModel { .. })
        ));
        // The connector serves any model no local or hosted prefix claims.
        assert!(
            open_inference(Some(connector()), None, None, &models("claude-haiku-5-5").each()).is_ok()
        );
        assert!(
            open_inference(Some(connector()), None, None, &models("claude-opus-5").each()).is_ok()
        );
        assert!(
            open_inference(Some(connector()), None, None, &models(TEST_MODEL).each()).is_ok(),
            "a configuration where every model routes did not open"
        );
    }

    /// Soul: an unroutable model is refused at `infer` as well as at open.
    #[tokio::test]
    async fn soul_routing_refuses_rather_than_falling_back() {
        let connector = Arc::new(StubPort) as Arc<dyn InferencePort>;
        let connector_only = RoutedInferencePort::new(Some(Arc::clone(&connector)), Vec::new());
        assert!(Arc::ptr_eq(
            connector_only.route(TEST_MODEL).unwrap(),
            &connector
        ));
        // A prefix that does not match, and no connector: the model has no
        // owner and routes nowhere.
        let unclaimed = RoutedInferencePort::new(
            None,
            vec![("hosted/".to_owned(), Arc::new(StubPort) as Arc<dyn InferencePort>)],
        );
        assert!(unclaimed.route(TEST_MODEL).is_none());
        let prepared =
            PreparedInference::prepare(TEST_RUNTIME, 4_102_444_800_000, prose_request("Say it."))
                .unwrap();
        for fault in [
            unclaimed
                .prepare(prose_request("Say it."))
                .expect_err("an unroutable model prepared"),
            unclaimed
                .infer(prepared)
                .await
                .expect_err("an unroutable model inferred"),
        ] {
            assert!(fault.integrity_was_violated(), "{fault:?}");
            assert!(
                fault.to_string().contains("no configured inference backend"),
                "{fault:?}"
            );
        }
    }
}
