//! Generic session token statistics and simulated cloud pricing calculator (`SessionStats`, `ModelPricing`).

use serde::{Deserialize, Serialize};

use crate::engine::ExecutionTarget;
use crate::llm::TokenUsage;

/// Per-million-token pricing rates in USD used for real & simulated cost comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    /// Human label for this pricing tier.
    pub tier_name: &'static str,
    /// USD per 1,000,000 input tokens.
    pub input_per_million_usd: f64,
    /// USD per 1,000,000 output tokens.
    pub output_per_million_usd: f64,
}

impl ModelPricing {
    /// Free local compute (CPU/GPU).
    pub const LOCAL_FREE: Self = Self {
        tier_name: "local",
        input_per_million_usd: 0.0,
        output_per_million_usd: 0.0,
    };

    /// Compact cloud reference tier (Claude 3.5 Haiku equivalent).
    pub const CLOUD_HAIKU: Self = Self {
        tier_name: "claude-haiku-equiv",
        input_per_million_usd: 0.80,
        output_per_million_usd: 4.00,
    };

    /// Frontier cloud reference tier (Claude 3.7 Sonnet equivalent).
    pub const CLOUD_SONNET: Self = Self {
        tier_name: "claude-sonnet-equiv",
        input_per_million_usd: 3.00,
        output_per_million_usd: 15.00,
    };

    /// Returns the actual pricing tier for a `(model_id, target)` pair.
    pub fn for_execution(model_id: &str, target: ExecutionTarget) -> Self {
        match target {
            ExecutionTarget::LocalCpu
            | ExecutionTarget::LocalGpu
            | ExecutionTarget::LocalCache => Self::LOCAL_FREE,
            ExecutionTarget::AwsBedrock | ExecutionTarget::AwsSageMaker => {
                let lower = model_id.to_ascii_lowercase();
                if lower.contains("sonnet") || lower.contains("opus") {
                    Self::CLOUD_SONNET
                } else {
                    Self::CLOUD_HAIKU
                }
            }
        }
    }

    /// Computes USD cost for `input_tokens` + `output_tokens`.
    pub fn cost_usd(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        (input_tokens as f64 / 1_000_000.0) * self.input_per_million_usd
            + (output_tokens as f64 / 1_000_000.0) * self.output_per_million_usd
    }
}

/// Cumulative per-session & global token, latency, optimization, and simulated pricing statistics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionStats {
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub prompt_opt_tokens_saved: u64,
    pub a2a_tokens_saved: u64,
    pub local_requests: u64,
    pub cloud_requests: u64,
    pub cache_hits: u64,
    pub total_latency_ms: u64,
    pub critiques_run: u64,
    pub corrections_recorded: u64,
    /// Actual estimated USD spend (always `$0.00` for local CPU/GPU/cache turns).
    pub actual_cost_usd: f64,
    /// Simulated USD cost if every turn had run on a compact cloud LLM (Haiku tier).
    pub simulated_haiku_usd: f64,
    /// Simulated USD cost if every turn had run on a frontier cloud LLM (Sonnet tier).
    pub simulated_sonnet_usd: f64,
}

impl SessionStats {
    /// Records one completed inference turn with its execution target, usage, latency, and cache state.
    pub fn record_turn(
        &mut self,
        model_id: &str,
        target: ExecutionTarget,
        usage: TokenUsage,
        latency_ms: u64,
        cached: bool,
    ) {
        self.turns += 1;
        let inp = usage.prompt_tokens as u64;
        let out = usage.completion_tokens as u64;
        self.input_tokens += inp;
        self.output_tokens += out;
        self.total_latency_ms += latency_ms;

        if cached {
            self.cache_hits += 1;
            self.cached_tokens += inp + out;
        } else {
            match target {
                ExecutionTarget::AwsBedrock | ExecutionTarget::AwsSageMaker => {
                    self.cloud_requests += 1;
                }
                _ => {
                    self.local_requests += 1;
                }
            }
        }

        let actual_rate = if cached {
            ModelPricing::LOCAL_FREE
        } else {
            ModelPricing::for_execution(model_id, target)
        };
        self.actual_cost_usd += actual_rate.cost_usd(inp, out);
        self.simulated_haiku_usd += ModelPricing::CLOUD_HAIKU.cost_usd(inp, out);
        self.simulated_sonnet_usd += ModelPricing::CLOUD_SONNET.cost_usd(inp, out);
    }

    /// Records tokens saved by prompt optimization or compact A2A messaging.
    pub fn record_prompt_opt_savings(&mut self, saved_tokens: u64) {
        self.prompt_opt_tokens_saved += saved_tokens;
    }

    /// Records tokens saved by compact Agent-to-Agent (`A2AMessage`) wire encoding.
    pub fn record_a2a_savings(&mut self, saved_tokens: u64) {
        self.a2a_tokens_saved += saved_tokens;
    }

    /// Records a self-critique pass (and whether a correction was stored).
    pub fn record_critique(&mut self, recorded_correction: bool) {
        self.critiques_run += 1;
        if recorded_correction {
            self.corrections_recorded += 1;
        }
    }

    /// Total tokens processed (`input_tokens + output_tokens`).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    /// Estimated USD saved compared to running all turns on the Haiku cloud reference tier.
    pub fn saved_vs_haiku_usd(&self) -> f64 {
        (self.simulated_haiku_usd - self.actual_cost_usd).max(0.0)
    }

    /// Estimated USD saved compared to running all turns on the Sonnet cloud reference tier.
    pub fn saved_vs_sonnet_usd(&self) -> f64 {
        (self.simulated_sonnet_usd - self.actual_cost_usd).max(0.0)
    }

    /// Mean output generation throughput across non-zero latency turns (tokens/sec).
    pub fn avg_tokens_per_sec(&self) -> f64 {
        if self.total_latency_ms == 0 {
            return 0.0;
        }
        (self.output_tokens as f64) / (self.total_latency_ms as f64 / 1000.0)
    }

    /// Merges another `SessionStats` snapshot into `self` (used when aggregating multi-agent pools).
    pub fn merge_from(&mut self, other: &Self) {
        self.turns += other.turns;
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_tokens += other.cached_tokens;
        self.prompt_opt_tokens_saved += other.prompt_opt_tokens_saved;
        self.a2a_tokens_saved += other.a2a_tokens_saved;
        self.local_requests += other.local_requests;
        self.cloud_requests += other.cloud_requests;
        self.cache_hits += other.cache_hits;
        self.total_latency_ms += other.total_latency_ms;
        self.critiques_run += other.critiques_run;
        self.corrections_recorded += other.corrections_recorded;
        self.actual_cost_usd += other.actual_cost_usd;
        self.simulated_haiku_usd += other.simulated_haiku_usd;
        self.simulated_sonnet_usd += other.simulated_sonnet_usd;
    }
}
