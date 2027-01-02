//! Isolated tests for `yggdryl::llm` (`Llm`, `format_prompt`, streaming, switching).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use yggdryl::engine::{
    BaseEngine, EngineKind, EngineMetrics, EngineStatus, ExecutionTarget, LoadedModel,
    StreamCallback,
};
use yggdryl::error::Result;
use yggdryl::llm::{
    BaseLlm, ChatMessage, FinishReason, GenerationConfig, GenerationRequest, GenerationResponse,
    Llm, StreamChunk, TokenUsage, format_prompt,
};
use yggdryl::model::{ModelArtifact, ModelFamily, ModelRegistry, ModelSpec};

struct EchoEngine;

#[async_trait]
impl BaseEngine for EchoEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Mock
    }
    fn name(&self) -> &str {
        "echo"
    }
    fn status(&self) -> EngineStatus {
        EngineStatus::Ready
    }
    fn supports_model(&self, _spec: &ModelSpec) -> bool {
        true
    }
    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        Ok(LoadedModel {
            model_id: artifact.spec.id.clone(),
            target: ExecutionTarget::LocalCpu,
            memory_bytes: 0,
            threads: 1,
        })
    }
    async fn unload_model(&self, _model_id: &str) -> Result<()> {
        Ok(())
    }
    async fn loaded_models(&self) -> Vec<LoadedModel> {
        vec![]
    }
    async fn generate(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse> {
        let last = request
            .messages
            .last()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        let reply = format!("[{}] {}", spec.id, last);
        if let Some(cb) = on_chunk {
            for (idx, word) in reply.split_inclusive(' ').enumerate() {
                cb(StreamChunk {
                    delta: word.to_string(),
                    token_index: idx,
                    is_final: false,
                });
            }
            cb(StreamChunk {
                delta: String::new(),
                token_index: 99,
                is_final: true,
            });
        }
        Ok(GenerationResponse {
            content: reply,
            model_id: spec.id.clone(),
            target: ExecutionTarget::LocalCpu,
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::new(4, 6),
            latency_ms: 2,
            cached: false,
        })
    }
    fn metrics(&self) -> EngineMetrics {
        EngineMetrics::default()
    }
}

#[test]
fn prompt_formatting_adapts_to_model_family() {
    let msgs = vec![ChatMessage::system("Be brief."), ChatMessage::user("Hi")];

    let chatml = format_prompt(&ModelFamily::SmolLm, &msgs);
    assert!(chatml.contains("<|im_start|>system\nBe brief.<|im_end|>"));
    assert!(chatml.ends_with("<|im_start|>assistant\n"));

    let llama3 = format_prompt(&ModelFamily::Llama, &msgs);
    assert!(llama3.starts_with("<|begin_of_text|>"));
    assert!(llama3.contains("<|start_header_id|>user<|end_header_id|>"));
}

#[tokio::test]
async fn llm_supports_model_switching_and_streaming() {
    let registry = Arc::new(ModelRegistry::with_presets());
    let llm = Llm::new(Arc::new(EchoEngine), registry, "smollm2-135m-q4").expect("llm");

    assert_eq!(llm.active_model().id, "smollm2-135m-q4");

    let chunks = Arc::new(Mutex::new(String::new()));
    let chunks_clone = Arc::clone(&chunks);
    let cb: StreamCallback = Arc::new(move |chunk| {
        chunks_clone.lock().unwrap().push_str(&chunk.delta);
    });

    let req = GenerationRequest::new(vec![ChatMessage::user("hello world")])
        .with_config(GenerationConfig::deterministic(32));
    let resp = llm.chat_stream(req, cb).await.expect("stream");
    assert_eq!(resp.content, "[smollm2-135m-q4] hello world");
    assert_eq!(*chunks.lock().unwrap(), "[smollm2-135m-q4] hello world");

    let switched = llm.set_model("qwen2.5-0.5b-q4").await.expect("switch");
    assert_eq!(switched.id, "qwen2.5-0.5b-q4");

    let r2 = llm
        .complete("ping", GenerationConfig::deterministic(16))
        .await
        .expect("complete");
    assert_eq!(r2.content, "[qwen2.5-0.5b-q4] ping");
}
