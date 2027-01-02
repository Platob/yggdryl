//! Mixture of Experts (`MoeRouter`) categorizing incoming tasks into semantic
//! `ContextCategory` domains, routing to optimal local/cloud models & prompt specialists,
//! pre-loading relevant Arrow IPC memories, and tracking per-expert live telemetry.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::memory::{ArrowMemoryStore, ContextCategory, DramPool, MemoryRecord, classify_context};
use crate::model::ModelRegistry;

/// Configuration profile for a single domain expert inside `MoeRouter`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpertProfile {
    /// Semantic domain handled by this expert.
    pub category: ContextCategory,
    /// Human-readable expert identifier (e.g. `"code_architect"`).
    pub name: String,
    /// Ordered model preference list (first compatible registered model is selected).
    pub preferred_models: Vec<String>,
    /// Concise system directive augmenting the agent system prompt for this domain.
    pub system_directive: String,
    /// Recommended sampling temperature for this domain.
    pub temperature: f64,
    /// Recommended max generation tokens.
    pub max_tokens: usize,
    /// Number of categorized memories to recall and inject into context.
    pub memory_top_k: usize,
}

/// Live telemetry accumulated for an individual expert.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExpertTelemetry {
    /// Total requests routed to this expert.
    pub requests: u64,
    /// Rolling EMA latency in milliseconds.
    pub ema_latency_ms: f64,
    /// Rolling EMA quality score (`0.0..=1.0`).
    pub ema_quality: f32,
    /// Total tokens generated under this expert.
    pub total_tokens: u64,
}

/// Combined profile + live telemetry snapshot for inspection (`/experts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpertSnapshot {
    /// Expert configuration profile.
    pub profile: ExpertProfile,
    /// Live accumulated telemetry.
    pub telemetry: ExpertTelemetry,
}

/// Routing output returned by `MoeRouter::route()`.
#[derive(Debug, Clone)]
pub struct ExpertDecision {
    /// Classified context category.
    pub category: ContextCategory,
    /// Selected expert profile.
    pub expert: ExpertProfile,
    /// Best available registered model ID chosen for this expert & current hardware.
    pub selected_model_id: String,
    /// Relevant categorized memories pre-loaded from `ArrowMemoryStore`.
    pub recalled_memories: Vec<MemoryRecord>,
}

/// Mixture-of-Experts router splitting usages across domain experts, optimal models,
/// and categorized Arrow IPC memory partitions.
pub struct MoeRouter {
    profiles: RwLock<BTreeMap<ContextCategory, ExpertProfile>>,
    telemetry: RwLock<BTreeMap<ContextCategory, ExpertTelemetry>>,
}

impl Default for MoeRouter {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl MoeRouter {
    /// Constructs a `MoeRouter` populated with tuned experts for every `ContextCategory`.
    pub fn with_defaults() -> Self {
        let mut map = BTreeMap::new();
        let defaults = vec![
            ExpertProfile {
                category: ContextCategory::Coding,
                name: "code_architect".to_string(),
                preferred_models: vec![
                    "qwen2.5-0.5b-q4".to_string(),
                    "smollm2-360m-q4".to_string(),
                    "smollm2-135m-q4".to_string(),
                    "aws-claude-sonnet".to_string(),
                ],
                system_directive: "Focus on clean, idiomatic, compilable code and reuse existing abstractions.".to_string(),
                temperature: 0.2,
                max_tokens: 384,
                memory_top_k: 4,
            },
            ExpertProfile {
                category: ContextCategory::Reasoning,
                name: "deep_reasoner".to_string(),
                preferred_models: vec![
                    "llama3-8b-q4".to_string(),
                    "qwen2.5-0.5b-q4".to_string(),
                    "aws-claude-sonnet".to_string(),
                    "smollm2-135m-q4".to_string(),
                ],
                system_directive: "Break down the problem step-by-step, weigh tradeoffs explicitly, and verify assumptions.".to_string(),
                temperature: 0.3,
                max_tokens: 384,
                memory_top_k: 4,
            },
            ExpertProfile {
                category: ContextCategory::Math,
                name: "math_quant".to_string(),
                preferred_models: vec![
                    "qwen2.5-0.5b-q4".to_string(),
                    "smollm2-135m-q4".to_string(),
                    "aws-claude-haiku".to_string(),
                ],
                system_directive: "Be exact with formulas, units, tensor dimensions, and numeric precision.".to_string(),
                temperature: 0.0,
                max_tokens: 256,
                memory_top_k: 3,
            },
            ExpertProfile {
                category: ContextCategory::SystemOps,
                name: "sys_ops".to_string(),
                preferred_models: vec![
                    "smollm2-360m-q4".to_string(),
                    "smollm2-135m-q4".to_string(),
                    "aws-claude-haiku".to_string(),
                ],
                system_directive: "Prioritize cross-platform safety, hardware efficiency, and deterministic commands.".to_string(),
                temperature: 0.2,
                max_tokens: 256,
                memory_top_k: 3,
            },
            ExpertProfile {
                category: ContextCategory::Knowledge,
                name: "knowledge_synth".to_string(),
                preferred_models: vec![
                    "smollm2-135m-q4".to_string(),
                    "smollm2-360m-q4".to_string(),
                    "aws-claude-haiku".to_string(),
                ],
                system_directive: "Provide crisp, accurate, directly verifiable explanations.".to_string(),
                temperature: 0.3,
                max_tokens: 256,
                memory_top_k: 4,
            },
            ExpertProfile {
                category: ContextCategory::Conversation,
                name: "fast_chat".to_string(),
                preferred_models: vec![
                    "smollm2-135m-q4".to_string(),
                    "smollm2-360m-q4".to_string(),
                    "aws-claude-haiku".to_string(),
                ],
                system_directive: "Respond concisely, clearly, and helpfully.".to_string(),
                temperature: 0.6,
                max_tokens: 192,
                memory_top_k: 2,
            },
            ExpertProfile {
                category: ContextCategory::SelfImprovement,
                name: "self_improver".to_string(),
                preferred_models: vec![
                    "qwen2.5-0.5b-q4".to_string(),
                    "smollm2-135m-q4".to_string(),
                    "aws-claude-sonnet".to_string(),
                ],
                system_directive: "Focus on measurable optimization: memory footprint, quantization quality, latency, and compaction.".to_string(),
                temperature: 0.1,
                max_tokens: 320,
                memory_top_k: 5,
            },
        ];

        for p in defaults {
            map.insert(p.category, p);
        }

        Self {
            profiles: RwLock::new(map),
            telemetry: RwLock::new(BTreeMap::new()),
        }
    }

    /// Registers or overrides an `ExpertProfile` for its `ContextCategory`.
    pub fn register_expert(&self, profile: ExpertProfile) {
        if let Ok(mut guard) = self.profiles.write() {
            guard.insert(profile.category, profile);
        }
    }

    /// Classifies `prompt`, chooses the optimal expert & best-fitting registered model,
    /// recalls categorized memories from `memory`, and optionally warms the context slice in `dram`.
    #[allow(clippy::too_many_arguments)]
    pub async fn route(
        &self,
        prompt: &str,
        fallback_model_id: &str,
        registry: &ModelRegistry,
        available_ram_bytes: u64,
        aws_ready: bool,
        memory: Option<&Arc<ArrowMemoryStore>>,
        dram: Option<&Arc<DramPool>>,
    ) -> ExpertDecision {
        let category = classify_context(prompt);
        let expert = self
            .profiles
            .read()
            .ok()
            .and_then(|g| g.get(&category).cloned())
            .unwrap_or_else(|| ExpertProfile {
                category,
                name: "fast_chat".to_string(),
                preferred_models: vec![fallback_model_id.to_string()],
                system_directive: "Respond concisely and accurately.".to_string(),
                temperature: 0.5,
                max_tokens: 256,
                memory_top_k: 2,
            });

        // Pick the highest-priority registered model that fits live RAM headroom (or cloud if ready).
        let safe_ram = ((available_ram_bytes as f64) * 0.70) as u64;
        let selected_model_id = expert
            .preferred_models
            .iter()
            .find(|id| {
                if let Ok(m) = registry.get(id) {
                    if m.is_remote_only() {
                        aws_ready
                    } else {
                        m.estimated_memory_bytes() <= safe_ram
                    }
                } else {
                    false
                }
            })
            .cloned()
            .unwrap_or_else(|| fallback_model_id.to_string());

        let recalled_memories = memory
            .map(|m| m.recall(prompt, Some(category), expert.memory_top_k))
            .unwrap_or_default();

        // Warm the expert's pre-loaded context digest in DramPool (RAM / auto-spill mmap) for rapid reuse.
        if let (Some(pool), false) = (dram, recalled_memories.is_empty()) {
            let digest = recalled_memories
                .iter()
                .map(|r| format!("[{}] {}", r.category, r.summary))
                .collect::<Vec<_>>()
                .join("\n");
            let cache_key = format!("moe_ctx_{}", category.as_str());
            let _ = pool.put(&cache_key, digest.as_bytes(), Some(900)).await;
        }

        ExpertDecision {
            category,
            expert,
            selected_model_id,
            recalled_memories,
        }
    }

    /// Updates live EMA latency, token volume, and quality score for `category`.
    pub fn record_outcome(
        &self,
        category: ContextCategory,
        latency_ms: u64,
        tokens: usize,
        quality_score: f32,
    ) {
        if let Ok(mut guard) = self.telemetry.write() {
            let t = guard.entry(category).or_default();
            let alpha = 0.25;
            let q = if quality_score.is_finite() {
                quality_score.clamp(0.0, 1.0)
            } else {
                0.75
            };
            if t.requests == 0 {
                t.ema_latency_ms = latency_ms as f64;
                t.ema_quality = q;
            } else {
                t.ema_latency_ms = (1.0 - alpha) * t.ema_latency_ms + alpha * (latency_ms as f64);
                t.ema_quality =
                    ((1.0 - alpha as f32) * t.ema_quality) + ((alpha as f32) * q);
            }
            t.requests += 1;
            t.total_tokens += tokens as u64;
        }
    }

    /// Returns snapshots of all registered experts paired with live telemetry.
    pub fn snapshots(&self) -> Vec<ExpertSnapshot> {
        let profiles = self.profiles.read().ok();
        let telemetry = self.telemetry.read().ok();
        let Some(p_guard) = profiles else {
            return Vec::new();
        };
        p_guard
            .values()
            .map(|p| {
                let tel = telemetry
                    .as_ref()
                    .and_then(|t| t.get(&p.category).cloned())
                    .unwrap_or_default();
                ExpertSnapshot {
                    profile: p.clone(),
                    telemetry: tel,
                }
            })
            .collect()
    }

    /// Promotes `model_id` (e.g. `yggdryl-local-q4`) to the front of every expert's
    /// preferred model list without duplicating existing entries.
    pub fn prioritize_model(&self, model_id: &str) {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.profiles.write() {
            for profile in guard.values_mut() {
                profile.preferred_models.retain(|m| m != trimmed);
                profile.preferred_models.insert(0, trimmed.to_string());
            }
        }
    }
}
