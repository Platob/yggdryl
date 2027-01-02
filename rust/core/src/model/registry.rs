//! Registry managing polymorphic `BaseModel` objects with hardware-aware recommendation.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use crate::error::{Error, Result};
use crate::hardware::HardwareProfile;
use crate::model::{
    BaseModel, Model, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelPresets,
    ModelSpec,
};

fn try_synthesize_cloud_model_spec(raw_id: &str) -> Option<ModelSpec> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    // 1. SageMaker endpoint (`sagemaker:<endpoint>` or `arn:aws:sagemaker:...`)
    if let Some(ep) = trimmed.strip_prefix("sagemaker:") {
        let ep_clean = ep.trim();
        if ep_clean.is_empty() {
            return None;
        }
        return Some(ModelSpec {
            id: trimmed.to_string(),
            display_name: format!("SageMaker {ep_clean}"),
            family: ModelFamily::Custom("sagemaker".to_string()),
            precision: ModelPrecision::CloudManaged,
            params_millions: 0,
            location: ModelLocation::AwsSageMaker {
                endpoint_name: ep_clean.to_string(),
            },
            cloud_fallback_id: None,
            capabilities: ModelCapabilities {
                chat: true,
                streaming: false,
                tool_calling: false,
                context_length: 8192,
            },
        });
    }
    if lower.starts_with("arn:aws:sagemaker:") {
        return Some(ModelSpec {
            id: trimmed.to_string(),
            display_name: format!("SageMaker {trimmed}"),
            family: ModelFamily::Custom("sagemaker".to_string()),
            precision: ModelPrecision::CloudManaged,
            params_millions: 0,
            location: ModelLocation::AwsSageMaker {
                endpoint_name: trimmed.to_string(),
            },
            cloud_fallback_id: None,
            capabilities: ModelCapabilities {
                chat: true,
                streaming: false,
                tool_calling: false,
                context_length: 8192,
            },
        });
    }

    // 2. Bedrock ARN, `<region>::<model_id>`, cross-region inference profile (`eu.*`, `us.*`, `apac.*`, `global.*`),
    // or canonical Bedrock provider model ID (`amazon.*`, `anthropic.*`, `meta.*`, `mistral.*`, `deepseek.*`, `cohere.*`, `ai21.*`, `qwen.*`)
    let is_bedrock = lower.starts_with("arn:aws:bedrock:")
        || (trimmed.contains("::") && trimmed.contains('.'))
        || ((lower.starts_with("eu.")
            || lower.starts_with("us.")
            || lower.starts_with("apac.")
            || lower.starts_with("global."))
            && trimmed.matches('.').count() >= 2)
        || (!trimmed.contains('/')
            && (lower.starts_with("amazon.")
                || lower.starts_with("anthropic.")
                || lower.starts_with("meta.")
                || lower.starts_with("mistral.")
                || lower.starts_with("deepseek.")
                || lower.starts_with("cohere.")
                || lower.starts_with("ai21.")
                || lower.starts_with("qwen.")));

    if !is_bedrock {
        return None;
    }

    let family = if lower.contains("claude") {
        ModelFamily::Claude
    } else if lower.contains("nova") || lower.contains("titan") {
        ModelFamily::AmazonNova
    } else if lower.contains("llama") {
        ModelFamily::Llama
    } else if lower.contains("mixtral") {
        ModelFamily::Mixtral
    } else if lower.contains("mistral") {
        ModelFamily::Mistral
    } else if lower.contains("deepseek") {
        ModelFamily::DeepSeek
    } else if lower.contains("qwen") {
        ModelFamily::Qwen3
    } else if lower.contains("gemma") {
        ModelFamily::Gemma
    } else {
        ModelFamily::Custom("bedrock".to_string())
    };

    let context_length = if lower.contains("nova-micro") || lower.contains("llama3") {
        128_000
    } else if lower.contains("nova-lite") || lower.contains("nova-pro") {
        300_000
    } else if lower.contains("claude-3") || lower.contains("claude-4") {
        200_000
    } else if lower.contains("titan-text-lite") {
        4_096
    } else {
        32_768
    };

    Some(ModelSpec {
        id: trimmed.to_string(),
        display_name: format!("AWS Bedrock ({trimmed})"),
        family,
        precision: ModelPrecision::CloudManaged,
        params_millions: 0,
        location: ModelLocation::AwsBedrock {
            model_id: trimmed.to_string(),
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length,
        },
    })
}

/// Thread-safe registry holding both local HuggingFace/S3 and remote AWS models.
pub struct ModelRegistry {
    models: RwLock<BTreeMap<String, Arc<dyn BaseModel>>>,
}

impl Default for ModelRegistry {
    fn default() -> Self {
        Self::with_presets()
    }
}

impl ModelRegistry {
    /// Creates an empty `ModelRegistry`.
    pub fn empty() -> Self {
        Self {
            models: RwLock::new(BTreeMap::new()),
        }
    }

    /// Creates a `ModelRegistry` pre-populated with local `hf` and remote `aws` presets.
    pub fn with_presets() -> Self {
        let registry = Self::empty();
        for preset in ModelPresets::all() {
            registry.register(Arc::new(preset));
        }
        registry
    }

    /// Creates a `ModelRegistry` pre-populated with both core presets and the extended dense/MoE catalog.
    pub fn with_extended_catalog() -> Self {
        let registry = Self::empty();
        for preset in ModelPresets::extended_all() {
            registry.register(Arc::new(preset));
        }
        registry
    }

    /// Registers or replaces a `BaseModel` by its `id()`.
    pub fn register(&self, model: Arc<dyn BaseModel>) {
        if let Ok(mut guard) = self.models.write() {
            guard.insert(model.id().to_string(), model);
        }
    }

    /// Removes a registered model by ID (case-insensitive fallback), returning the removed entry if found.
    pub fn remove(&self, model_id: &str) -> Option<Arc<dyn BaseModel>> {
        let trimmed = model_id.trim();
        let mut guard = self.models.write().ok()?;
        if let Some(exact) = guard.remove(trimmed) {
            return Some(exact);
        }
        let key = guard
            .keys()
            .find(|k| k.eq_ignore_ascii_case(trimmed))
            .cloned()?;
        guard.remove(&key)
    }

    /// Looks up a registered model by ID (permissively trims whitespace, falls back to
    /// case-insensitive match, and dynamically synthesizes valid AWS Bedrock / SageMaker
    /// cloud model identifiers such as `eu.amazon.nova-micro-v1:0` or `sagemaker:<endpoint>`).
    pub fn get(&self, model_id: &str) -> Result<Arc<dyn BaseModel>> {
        let trimmed = model_id.trim();
        {
            let guard = self
                .models
                .read()
                .map_err(|_| Error::Config("model registry lock poisoned".to_string()))?;
            if let Some(exact) = guard.get(trimmed) {
                return Ok(Arc::clone(exact));
            }
            if let Some((_, found)) = guard.iter().find(|(k, _)| k.eq_ignore_ascii_case(trimmed)) {
                return Ok(Arc::clone(found));
            }
        }
        if let Some(spec) = try_synthesize_cloud_model_spec(trimmed) {
            let model: Arc<dyn BaseModel> = Arc::new(Model::new(spec));
            self.register(Arc::clone(&model));
            return Ok(model);
        }
        Err(Error::ModelNotFound(trimmed.to_string()))
    }

    /// Returns all registered model specs in deterministic sorted order.
    pub fn list(&self) -> Vec<ModelSpec> {
        let Ok(guard) = self.models.read() else {
            return Vec::new();
        };
        guard.values().map(|m| m.spec().clone()).collect()
    }

    /// Recommends the best-fitting local model for `profile`, falling back to AWS if configured.
    pub fn recommend_for_hardware(
        &self,
        profile: &HardwareProfile,
        ram_headroom: f32,
        aws_enabled: bool,
    ) -> Option<ModelSpec> {
        let guard = self.models.read().ok()?;
        let safe_budget = ((profile.available_memory_bytes as f64)
            * (1.0 - ram_headroom.clamp(0.05, 0.8) as f64)) as u64;

        let best_local = guard
            .values()
            .filter(|m| {
                !m.is_remote_only()
                    && (m.estimated_memory_bytes() <= safe_budget
                        || (m.spec().geometry().is_moe
                            && m.spec().minimum_resident_bytes() <= safe_budget))
            })
            .max_by_key(|m| m.spec().params_millions)
            .map(|m| m.spec().clone());

        if best_local.is_some() {
            return best_local;
        }

        if aws_enabled {
            return guard
                .values()
                .find(|m| m.is_remote_only())
                .map(|m| m.spec().clone());
        }

        guard
            .values()
            .filter(|m| !m.is_remote_only())
            .min_by_key(|m| m.estimated_memory_bytes())
            .map(|m| m.spec().clone())
    }
}
