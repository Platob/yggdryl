//! Dynamic live `Scheduler` scoring and ranking all available local and cloud backends
//! in real time without rigid local-only / cloud-only segregation.

use std::sync::Arc;

use crate::aws::{AwsBackend, AwsConfig};
use crate::config::{OptimizationGoal, SchedulerConfig};
use crate::engine::{EngineKind, EngineStatus, ExecutionTarget};
use crate::error::{Error, Result};
use crate::hardware::{
    AcceleratorKind, BackendSnapshot, BaseHardwareProbe, ComputeTier, HardwareProfile, Placement,
    ResourceBudget,
};
use crate::model::{ModelLocation, ModelSpec};

/// Live auto-adaptive scheduler continuously ranking all registered backends
/// using real-time host RAM/CPU telemetry, model warmness, EMA speed, and health.
pub struct Scheduler {
    probe: Arc<dyn BaseHardwareProbe>,
    config: SchedulerConfig,
    aws: AwsConfig,
}

impl Scheduler {
    /// Creates a new dynamic `Scheduler`.
    pub fn new(
        probe: Arc<dyn BaseHardwareProbe>,
        config: SchedulerConfig,
        aws: AwsConfig,
    ) -> Self {
        Self { probe, config, aws }
    }

    /// Returns a fresh hardware snapshot from the underlying probe.
    pub fn hardware_profile(&self) -> HardwareProfile {
        self.probe.probe()
    }

    /// Returns the active live optimization goal.
    pub fn goal(&self) -> OptimizationGoal {
        self.config.goal
    }

    /// Updates the live optimization goal at runtime.
    pub fn set_goal(&mut self, goal: OptimizationGoal) {
        self.config.goal = goal;
    }

    /// Computes a safe local `ResourceBudget` tailored to `profile`.
    pub fn compute_budget(&self, profile: &HardwareProfile) -> ResourceBudget {
        let headroom = self.config.ram_safety_headroom.clamp(0.05, 0.80) as f64;
        let max_memory_bytes = ((profile.available_memory_bytes as f64) * (1.0 - headroom)) as u64;

        let ratio = self.config.cpu_thread_ratio.clamp(0.10, 1.0) as f64;
        let recommended_threads = ((profile.logical_cores as f64) * ratio).round() as usize;
        let recommended_threads = recommended_threads.clamp(1, profile.logical_cores.max(1));

        let tier_context = match profile.tier {
            ComputeTier::Edge => 1024,
            ComputeTier::Laptop => 2048,
            ComputeTier::Workstation => 4096,
            ComputeTier::Server => 8192,
        };
        let recommended_context_tokens = tier_context.min(self.config.max_context_tokens);

        ResourceBudget {
            max_memory_bytes,
            recommended_threads,
            recommended_context_tokens,
        }
    }

    /// Dynamically scores and ranks all eligible backends for `(model, prompt_tokens)`
    /// based on live host hardware, backend warmness, EMA speed, and circuit-breaker health.
    pub fn rank_backends(
        &self,
        model: &ModelSpec,
        prompt_tokens: usize,
        backends: &[BackendSnapshot],
    ) -> Vec<Placement> {
        let profile = self.probe.probe();
        let budget = self.compute_budget(&profile);
        let local_target = match profile.accelerator {
            AcceleratorKind::Cuda | AcceleratorKind::Metal | AcceleratorKind::Rocm => {
                ExecutionTarget::LocalGpu
            }
            AcceleratorKind::CpuOnly | AcceleratorKind::GenericGpu => ExecutionTarget::LocalCpu,
        };
        let aws_target = self.preferred_aws_target(model);

        // Estimate extra KV cache bytes proportional to prompt length (~128 KiB per 1k tokens per B params).
        let kv_extra_bytes = (prompt_tokens as u64) * 512;
        let needed_bytes = model.estimated_memory_bytes().saturating_add(kv_extra_bytes);

        let mut ranked = Vec::new();

        for b in backends {
            if !matches!(b.status, EngineStatus::Ready) {
                continue;
            }

            match b.kind {
                EngineKind::Local | EngineKind::Mock => {
                    if model.location.is_remote_endpoint() && b.kind == EngineKind::Local {
                        continue;
                    }
                    if needed_bytes > profile.available_memory_bytes && !model.location.is_remote_endpoint() {
                        continue;
                    }

                    let fits_comfortably = needed_bytes <= budget.max_memory_bytes;
                    let is_warm = b.warm_models.iter().any(|m| m == &model.id);

                    let mut score = match self.config.goal {
                        OptimizationGoal::Balanced => if fits_comfortably { 85.0 } else { 30.0 },
                        OptimizationGoal::LowCost => if fits_comfortably { 98.0 } else { 45.0 },
                        OptimizationGoal::LowLatency => if fits_comfortably { 70.0 } else { 20.0 },
                        OptimizationGoal::MaxQuality => if fits_comfortably { 55.0 } else { 15.0 },
                    };

                    if is_warm {
                        score += 18.0;
                    }
                    if local_target == ExecutionTarget::LocalGpu {
                        score += 15.0;
                    }
                    score += speed_bonus(b, self.config.goal);
                    score -= health_penalty(b);

                    let target = if b.kind == EngineKind::Mock {
                        ExecutionTarget::LocalCpu
                    } else {
                        local_target
                    };
                    let rationale = format!(
                        "live score {:.1}: '{}' on {} ({} MiB needed <= {} MiB safe, warm={}, tier={}, goal={})",
                        score,
                        model.id,
                        target,
                        needed_bytes / (1024 * 1024),
                        budget.max_memory_bytes / (1024 * 1024),
                        is_warm,
                        profile.tier,
                        self.config.goal
                    );

                    ranked.push(Placement {
                        backend_name: b.name.clone(),
                        backend_kind: b.kind,
                        target,
                        effective_model_id: model.id.clone(),
                        score,
                        budget,
                        rationale,
                    });
                }

                EngineKind::Aws => {
                    let effective_id = if model.location.is_remote_endpoint() {
                        model.id.clone()
                    } else {
                        model
                            .cloud_fallback_id
                            .clone()
                            .unwrap_or_else(|| self.aws.default_remote_model.clone())
                    };

                    let mut score = match self.config.goal {
                        OptimizationGoal::Balanced => 62.0,
                        OptimizationGoal::LowCost => 35.0,
                        OptimizationGoal::LowLatency => 78.0,
                        OptimizationGoal::MaxQuality => 92.0,
                    };

                    // Favor cloud extension naturally for heavy models or long contexts.
                    if model.location.is_remote_endpoint() {
                        score += 40.0;
                    } else if needed_bytes > budget.max_memory_bytes {
                        score += 30.0;
                    }
                    if prompt_tokens > budget.recommended_context_tokens {
                        score += 25.0;
                    }

                    score += speed_bonus(b, self.config.goal);
                    score -= health_penalty(b);

                    let rationale = format!(
                        "live score {:.1}: cloud offload '{}' -> '{}' via {} (goal={}, cooldown={})",
                        score,
                        model.id,
                        effective_id,
                        aws_target,
                        self.config.goal,
                        b.in_cooldown
                    );

                    ranked.push(Placement {
                        backend_name: b.name.clone(),
                        backend_kind: b.kind,
                        target: aws_target,
                        effective_model_id: effective_id,
                        score,
                        budget,
                        rationale,
                    });
                }

                EngineKind::Hybrid => {}
            }
        }

        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked
    }

    /// Selects the highest-scoring live `Placement` across `backends`.
    pub fn decide(
        &self,
        model: &ModelSpec,
        prompt_tokens: usize,
        backends: &[BackendSnapshot],
    ) -> Result<Placement> {
        self.rank_backends(model, prompt_tokens, backends)
            .into_iter()
            .next()
            .ok_or_else(|| {
                let profile = self.probe.probe();
                Error::InsufficientResources(format!(
                    "no ready backend can run '{}' (~{} MiB needed, {} MiB host RAM available)",
                    model.id,
                    model.estimated_memory_bytes() / (1024 * 1024),
                    profile.available_memory_bytes / (1024 * 1024)
                ))
            })
    }

    fn preferred_aws_target(&self, model: &ModelSpec) -> ExecutionTarget {
        match &model.location {
            ModelLocation::AwsSageMaker { .. } => ExecutionTarget::AwsSageMaker,
            ModelLocation::AwsBedrock { .. } => ExecutionTarget::AwsBedrock,
            _ => match self.aws.backend {
                AwsBackend::Bedrock => ExecutionTarget::AwsBedrock,
                AwsBackend::SageMaker => ExecutionTarget::AwsSageMaker,
            },
        }
    }
}

fn speed_bonus(b: &BackendSnapshot, goal: OptimizationGoal) -> f64 {
    let weight = match goal {
        OptimizationGoal::LowLatency => 1.5,
        OptimizationGoal::Balanced => 0.7,
        _ => 0.3,
    };
    let tps_bonus = b
        .ema_tokens_per_sec
        .map(|tps| (tps.min(100.0) / 100.0) * 15.0)
        .unwrap_or(0.0);
    let latency_penalty = b
        .ema_latency_ms
        .map(|ms| (ms / 500.0).min(15.0))
        .unwrap_or(0.0);
    (tps_bonus - latency_penalty) * weight
}

fn health_penalty(b: &BackendSnapshot) -> f64 {
    let failure_pen = (b.consecutive_failures as f64) * 20.0;
    let cooldown_pen = if b.in_cooldown { 60.0 } else { 0.0 };
    failure_pen + cooldown_pen
}
