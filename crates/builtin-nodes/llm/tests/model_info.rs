mod support;

use mf_runtime::{
    ExecutionContext, FlowNode, Inputs, NodeMetadata, NodePorts, NodeRegistry, NodeResult,
    NodeValue, PortSpec, StreamCancellation, ValueType,
};
use mfn_llm::{
    LIST_MODELS_KIND, LlmExecutionError, MODEL_INFO_KIND, ModelInfoOutputs, ModelInfoQuery,
    ModelListOutputs, ModelListQuery, list_models, query_model_info,
};
use serde_json::json;
use std::{error::Error, time::Duration};
use support::{Reply, Server};

fn context_with_key(api_key: &str) -> ExecutionContext {
    let source: FlowNode<()> = FlowNode {
        definition_id: "params".into(),
        node: (),
        metadata: NodeMetadata {
            ports: NodePorts {
                inputs: vec![],
                outputs: vec![PortSpec::new("api_key", ValueType::String, true)],
            },
            ..Default::default()
        },
        output_keys: std::sync::OnceLock::new(),
    };
    ExecutionContext::for_message(
        &source,
        NodeResult {
            outputs: [("api_key".into(), api_key.into())].into(),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn query_model_info_normalizes_context_window_and_handles_keyless_requests() {
    let server = Server::start_models(vec![
        Reply::models(json!([
            {
                "id": "openrouter/claude-sonnet",
                "name": "Claude Sonnet",
                "owned_by": "anthropic",
                "created": 1700000000,
                "context_length": 200000,
                "top_provider": {"max_completion_tokens": 16384}
            }
        ])),
        Reply::models(json!([
            {
                "id": "gpt-4o",
                "owned_by": "system"
            }
        ])),
    ]);
    let context = ExecutionContext::default();

    let mut query = ModelInfoQuery::new("openrouter/claude-sonnet", &server.base_url);
    query.api_key = Some("synthetic-key".into());
    let info = query_model_info(&query, &context).unwrap().unwrap();
    assert_eq!(info.id, "openrouter/claude-sonnet");
    assert_eq!(info.name.as_deref(), Some("Claude Sonnet"));
    assert_eq!(info.owned_by.as_deref(), Some("anthropic"));
    assert_eq!(info.created_at, Some(1_700_000_000));
    assert_eq!(info.context_window, Some(200_000));
    assert_eq!(info.max_output_tokens, Some(16_384));

    let keyless = ModelInfoQuery::new("gpt-4o", &server.base_url);
    let minimal = query_model_info(&keyless, &context).unwrap().unwrap();
    assert_eq!(minimal.id, "gpt-4o");
    assert_eq!(minimal.context_window, None);
    assert_eq!(minimal.max_output_tokens, None);

    let requests = server.model_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].headers.starts_with("GET /prefix/v1/models "));
    assert!(
        requests[0]
            .headers
            .to_ascii_lowercase()
            .contains("authorization: bearer synthetic-key")
    );
    assert!(
        !requests[1]
            .headers
            .to_ascii_lowercase()
            .contains("authorization:")
    );
    assert!(server.requests().is_empty());
}

#[test]
fn query_model_info_does_not_follow_redirects_and_hides_provider_error_bodies() {
    let target = Server::start_models(vec![Reply::models(json!([
        {"id": "example-model", "context_window": 64000}
    ]))]);
    let mut redirect = Reply::json(json!({"error": {"message": "secret-redirect-body"}}));
    redirect.status = 302;
    redirect
        .headers
        .push(("Location".into(), format!("{}/models", target.base_url)));
    let mut failure = Reply::json(json!({"error": {"message": "private-upstream-secret"}}));
    failure.status = 403;
    let server = Server::start_models(vec![redirect, failure]);
    let context = ExecutionContext::default();

    let query = ModelInfoQuery::new("example-model", &server.base_url);
    let redirect_error = query_model_info(&query, &context).unwrap_err();
    assert!(matches!(
        redirect_error,
        LlmExecutionError::Provider {
            status: Some(302),
            ..
        }
    ));
    assert!(!redirect_error.to_string().contains("secret-redirect-body"));
    assert!(
        !format!("{redirect_error:?}").contains("secret-redirect-body"),
        "{redirect_error:?}"
    );
    assert!(target.model_requests().is_empty());
    assert!(target.requests().is_empty());

    let forbidden_error = query_model_info(&query, &context).unwrap_err();
    assert!(matches!(
        forbidden_error,
        LlmExecutionError::Provider {
            status: Some(403),
            ..
        }
    ));
    assert!(
        !forbidden_error
            .to_string()
            .contains("private-upstream-secret")
    );
    assert!(!format!("{forbidden_error:?}").contains("private-upstream-secret"));
    let source = forbidden_error.source().unwrap();
    assert!(source.is::<Box<rig_core::error::ProviderError>>());
    assert_eq!(server.model_requests().len(), 2);
}

#[test]
fn model_info_node_publishes_found_missing_and_captured_failure_outputs() {
    let mut forbidden = Reply::json(json!({"error": {"message": "hidden-provider-detail"}}));
    forbidden.status = 403;
    let server = Server::start_models(vec![
        Reply::models(json!([
            {"id": "vllm-model", "max_model_len": 32768, "max_output_tokens": 4096}
        ])),
        Reply::models(json!([
            {"id": "other-model", "context_window": 16384}
        ])),
        forbidden,
    ]);
    let registry = NodeRegistry::from_inventory().unwrap();
    let factory = registry.get(MODEL_INFO_KIND).unwrap();

    // Found with limits.
    let prepared = factory
        .instantiate(json!({
            "model": "vllm-model",
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"}
        }))
        .unwrap();
    let mut context = context_with_key("node-key");
    let result = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap();
    assert!(result.skipped.contains("error"));
    assert!(!result.skipped.contains("context_window"));
    assert!(!result.skipped.contains("max_output_tokens"));
    let outputs = ModelInfoOutputs::from_values(result.outputs).unwrap();
    assert_eq!(outputs.status, "succeeded");
    assert_eq!(outputs.model, "vllm-model");
    assert_eq!(outputs.context_window, Some(32_768));
    assert_eq!(outputs.max_output_tokens, Some(4_096));
    assert_eq!(outputs.info.context_window, Some(32_768));

    // Model absent from listing.
    let mut context = context_with_key("");
    let result = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap();
    assert!(result.skipped.contains("context_window"));
    assert!(result.skipped.contains("max_output_tokens"));
    assert!(result.skipped.contains("error"));
    assert!(!result.skipped.contains("info"));
    let outputs = ModelInfoOutputs::from_values(result.outputs).unwrap();
    assert_eq!(outputs.status, "not_found");
    assert_eq!(outputs.info.id, "vllm-model");
    assert_eq!(outputs.info.context_window, None);

    // Captured failure preserves non-skipped info object and hides provider body.
    let captured = factory
        .instantiate(json!({
            "model": "vllm-model",
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"},
            "capture_errors": true
        }))
        .unwrap();
    let mut context = context_with_key("node-key");
    let result = captured
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap();
    assert!(result.skipped.contains("context_window"));
    assert!(result.skipped.contains("max_output_tokens"));
    assert!(!result.skipped.contains("info"));
    assert!(!result.skipped.contains("error"));
    let outputs = ModelInfoOutputs::from_values(result.outputs).unwrap();
    assert_eq!(outputs.status, "failed");
    assert_eq!(outputs.info.context_window, None);
    let error = outputs.error.unwrap();
    assert!(error.contains("HTTP 403"), "{error}");
    assert!(!error.contains("hidden-provider-detail"), "{error}");
}

#[test]
fn model_info_node_fails_fast_on_missing_credentials_and_preserves_cancellation() {
    let mut slow = Reply::models(json!([{"id": "example-model", "context_window": 32768}]));
    slow.header_delay = Duration::from_secs(2);
    let server = Server::start_models(vec![slow]);
    let registry = NodeRegistry::from_inventory().unwrap();
    let factory = registry.get(MODEL_INFO_KIND).unwrap();

    // Missing environment credential fails before any request, even with capture_errors.
    let prepared = factory
        .instantiate(json!({
            "model": "example-model",
            "base_url": server.base_url,
            "api_key_env": "MINIFLOW_LLM_MODEL_INFO_MISSING_KEY",
            "capture_errors": true
        }))
        .unwrap();
    let mut context = ExecutionContext::default();
    let error = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("MINIFLOW_LLM_MODEL_INFO_MISSING_KEY")
    );
    assert!(server.model_requests().is_empty());

    // Cancellation is not swallowed by capture_errors.
    let prepared = factory
        .instantiate(json!({
            "model": "example-model",
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"},
            "capture_errors": true
        }))
        .unwrap();
    let mut context = context_with_key("");
    let cancellation = StreamCancellation::default();
    cancellation.cancel(
        mf_runtime::StreamExecutionSnafu {
            message: "cancelled model info test",
        }
        .build(),
    );
    context.set_cancellation(cancellation);
    let error = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(server.model_requests().is_empty());
}

#[test]
fn list_models_preserves_provider_order_normalizes_entries_and_deduplicates_ids() {
    let server = Server::start_models(vec![Reply::models(json!([
        {"id": ""},
        {"id": "   "},
        {"owned_by": "missing-id"},
        {
            "id": "first-model",
            "name": "First Model",
            "context_length": 131072,
            "max_output_tokens": 8192
        },
        {
            "id": "second-model",
            "owned_by": "provider"
        },
        {
            "id": "first-model",
            "context_length": 4096
        }
    ]))]);
    let mut query = ModelListQuery::new(&server.base_url);
    query.api_key = Some("list-key".into());
    let models = list_models(&query, &ExecutionContext::default()).unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "first-model");
    assert_eq!(models[0].name.as_deref(), Some("First Model"));
    assert_eq!(models[0].context_window, Some(131_072));
    assert_eq!(models[0].max_output_tokens, Some(8_192));
    assert_eq!(models[1].id, "second-model");
    assert_eq!(models[1].owned_by.as_deref(), Some("provider"));
    assert_eq!(models[1].context_window, None);
    let requests = server.model_requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .headers
            .to_ascii_lowercase()
            .contains("authorization: bearer list-key")
    );
}

#[test]
fn query_model_info_enforces_timeout() {
    let mut slow = Reply::models(json!([{"id": "example-model", "context_window": 32768}]));
    slow.header_delay = Duration::from_millis(500);
    let server = Server::start_models(vec![slow]);
    let mut query = ModelInfoQuery::new("example-model", &server.base_url);
    query.timeout_ms = 50;
    let error = query_model_info(&query, &ExecutionContext::default()).unwrap_err();
    assert!(
        matches!(error, LlmExecutionError::Future { .. }),
        "{error:?}"
    );
}

#[test]
fn model_info_rejects_invalid_config_query_inputs_and_propagates_uncaptured_errors() {
    let registry = NodeRegistry::from_inventory().unwrap();
    let factory = registry.get(MODEL_INFO_KIND).unwrap();

    // Static config validation rejects literal api_key and templated api_key_env.
    assert!(
        factory
            .instantiate(json!({
                "model": "example-model",
                "base_url": "https://example.invalid/v1",
                "api_key": "literal-secret"
            }))
            .is_err()
    );
    assert!(
        factory
            .instantiate(json!({
                "model": "example-model",
                "base_url": "https://example.invalid/v1",
                "api_key_env": {"$ref": "params.env_name"}
            }))
            .is_err()
    );

    // Direct query APIs validate timeout_ms and model before network I/O.
    let mut zero_timeout = ModelListQuery::new("https://example.invalid/v1");
    zero_timeout.timeout_ms = 0;
    assert!(matches!(
        list_models(&zero_timeout, &ExecutionContext::default()),
        Err(LlmExecutionError::Configuration { .. })
    ));
    let blank_model = ModelInfoQuery::new("   ", "https://example.invalid/v1");
    assert!(matches!(
        query_model_info(&blank_model, &ExecutionContext::default()),
        Err(LlmExecutionError::Configuration { .. })
    ));

    // Uncaptured provider error fails the node rather than returning status="failed".
    let mut forbidden = Reply::json(json!({"error": {"message": "forbidden"}}));
    forbidden.status = 403;
    let mut bad_payload = Reply::json(json!({"not_data": []}));
    bad_payload.status = 200;
    let server = Server::start_models(vec![forbidden, bad_payload]);
    let prepared = factory
        .instantiate(json!({
            "model": "example-model",
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"}
        }))
        .unwrap();
    let mut context = context_with_key("node-key");
    let err = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap_err();
    assert!(err.to_string().contains("HTTP 403"), "{err}");

    // Missing `data` array in 200 response returns InvalidResponse error.
    let query = ModelListQuery::new(&server.base_url);
    assert!(matches!(
        list_models(&query, &ExecutionContext::default()),
        Err(LlmExecutionError::InvalidResponse { .. })
    ));
}

#[test]
fn list_models_node_publishes_models_and_handles_failures() {
    let mut forbidden = Reply::json(json!({"error": {"message": "hidden-list-detail"}}));
    forbidden.status = 403;
    let mut server_error = Reply::json(json!({"error": {"message": "hidden-500-detail"}}));
    server_error.status = 500;
    let server = Server::start_models(vec![
        Reply::models(json!([
            {"id": "first-model", "context_window": 131072},
            {"id": "first-model", "context_window": 1024},
            {"id": "second-model", "owned_by": "provider"}
        ])),
        forbidden,
        server_error,
    ]);
    let registry = NodeRegistry::from_inventory().unwrap();
    let factory = registry.get(LIST_MODELS_KIND).unwrap();

    // Successful listing omits error port and preserves provider order + deduplication.
    let prepared = factory
        .instantiate(json!({
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"}
        }))
        .unwrap();
    let mut context = context_with_key("list-node-key");
    let result = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap();
    assert!(result.skipped.contains("error"));
    let outputs = ModelListOutputs::from_values(result.outputs).unwrap();
    assert_eq!(outputs.status, "succeeded");
    assert_eq!(outputs.models.len(), 2);
    assert_eq!(outputs.models[0].id, "first-model");
    assert_eq!(outputs.models[0].context_window, Some(131_072));
    assert_eq!(outputs.models[1].id, "second-model");
    assert_eq!(outputs.error, None);

    // Uncaptured error fails execution.
    let mut context = context_with_key("list-node-key");
    let err = prepared
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap_err();
    assert!(err.to_string().contains("HTTP 403"), "{err}");

    // Captured failure publishes empty models list and redacted error message.
    let captured = factory
        .instantiate(json!({
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"},
            "capture_errors": true
        }))
        .unwrap();
    let mut context = context_with_key("list-node-key");
    let result = captured
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap();
    assert!(!result.skipped.contains("error"));
    let outputs = ModelListOutputs::from_values(result.outputs).unwrap();
    assert_eq!(outputs.status, "failed");
    assert!(outputs.models.is_empty());
    let error = outputs.error.unwrap();
    assert!(error.contains("HTTP 500"), "{error}");
    assert!(!error.contains("hidden-500-detail"), "{error}");

    // Missing credentials fail fast even with capture_errors.
    let missing_key = factory
        .instantiate(json!({
            "base_url": server.base_url,
            "api_key_env": "MINIFLOW_LLM_LIST_MODELS_MISSING_KEY",
            "capture_errors": true
        }))
        .unwrap();
    let mut context = ExecutionContext::default();
    let err = missing_key
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("MINIFLOW_LLM_LIST_MODELS_MISSING_KEY"),
        "{err}"
    );

    // Cancellation propagates rather than returning status="failed".
    let mut context = context_with_key("");
    let cancellation = StreamCancellation::default();
    cancellation.cancel(
        mf_runtime::StreamExecutionSnafu {
            message: "cancelled list models test",
        }
        .build(),
    );
    context.set_cancellation(cancellation);
    let err = captured
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut context)
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    assert_eq!(server.model_requests().len(), 3);
}

#[test]
fn discovery_queries_and_nodes_send_default_and_configured_user_agent() {
    let default_ua = mfn_llm::default_user_agent();
    let models = json!([{"id": "example-model", "context_window": 65536}]);
    let server = Server::start_models(vec![
        Reply::models(models.clone()),
        Reply::models(models.clone()),
        Reply::models(models.clone()),
        Reply::models(models.clone()),
        Reply::models(models),
    ]);
    let context = ExecutionContext::default();

    // Direct queries: default and custom User-Agent.
    let default_query = ModelListQuery::new(&server.base_url);
    assert_eq!(list_models(&default_query, &context).unwrap().len(), 1);

    let mut custom_query = ModelInfoQuery::new("example-model", &server.base_url);
    custom_query.user_agent = Some("custom-query/1.0".into());
    assert!(query_model_info(&custom_query, &context).unwrap().is_some());

    // Invalid direct query User-Agent fails before network I/O.
    let mut invalid_query = ModelListQuery::new(&server.base_url);
    invalid_query.user_agent = Some("bad\r\nheader".into());
    assert!(matches!(
        list_models(&invalid_query, &context),
        Err(LlmExecutionError::Configuration { .. })
    ));

    // Nodes: llm.model_info custom, llm.model_info null fallback, llm.list_models custom.
    let registry = NodeRegistry::from_inventory().unwrap();
    let info_factory = registry.get(MODEL_INFO_KIND).unwrap();
    let list_factory = registry.get(LIST_MODELS_KIND).unwrap();

    let info_custom = info_factory
        .instantiate(json!({
            "model": "example-model",
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"},
            "user_agent": "info-node/3.0"
        }))
        .unwrap();
    let mut ctx = context_with_key("");
    info_custom
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut ctx)
        .unwrap();

    let info_null = info_factory
        .instantiate(json!({
            "model": "example-model",
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"},
            "user_agent": null
        }))
        .unwrap();
    let mut ctx = context_with_key("");
    info_null
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut ctx)
        .unwrap();

    let list_custom = list_factory
        .instantiate(json!({
            "base_url": server.base_url,
            "api_key": {"$ref": "params.api_key"},
            "user_agent": "list-node/4.0"
        }))
        .unwrap();
    let mut ctx = context_with_key("");
    list_custom
        .execution
        .as_task_node()
        .unwrap()
        .execute(Inputs::new(), &mut ctx)
        .unwrap();

    let requests = server.model_requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[0].header("user-agent"), Some(default_ua.as_str()));
    assert_eq!(requests[1].header("user-agent"), Some("custom-query/1.0"));
    assert_eq!(requests[2].header("user-agent"), Some("info-node/3.0"));
    assert_eq!(requests[3].header("user-agent"), Some(default_ua.as_str()));
    assert_eq!(requests[4].header("user-agent"), Some("list-node/4.0"));
}
