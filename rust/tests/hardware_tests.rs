//! Isolated tests for `yggdryl::hardware` (`SystemProbe`, `StaticProbe`, `ComputeTier`, live `Scheduler`).

use std::sync::Arc;

use yggdryl::aws::{AwsBackend, AwsConfig};
use yggdryl::config::{OptimizationGoal, SchedulerConfig};
use yggdryl::engine::{EngineKind, EngineStatus, ExecutionTarget};
use yggdryl::hardware::{
    AcceleratorKind, BackendSnapshot, BaseHardwareProbe, ComputeTier, HardwareProfile, Scheduler,
    StaticProbe, SystemProbe,
};
use yggdryl::model::{BaseModel, ModelPresets};

fn make_profile(ram_gib: u64, avail_gib: u64, cores: usize, accel: AcceleratorKind) -> HardwareProfile {
    const GIB: u64 = 1024 * 1024 * 1024;
    let total = ram_gib * GIB;
    let available = avail_gib * GIB;
    let tier = HardwareProfile::classify_tier(total, cores, accel, None);
    HardwareProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Test CPU".to_string(),
        physical_cores: cores,
        logical_cores: cores * 2,
        total_memory_bytes: total,
        available_memory_bytes: available,
        accelerator: accel,
        gpu_vram_bytes: None,
        tier,
    }
}

fn backend_snap(name: &str, kind: EngineKind, warm: &[&str]) -> BackendSnapshot {
    BackendSnapshot {
        name: name.to_string(),
        kind,
        status: EngineStatus::Ready,
        warm_models: warm.iter().map(|s| (*s).to_string()).collect(),
        ema_latency_ms: None,
        ema_tokens_per_sec: None,
        consecutive_failures: 0,
        in_cooldown: false,
        total_requests: 0,
    }
}

#[test]
fn live_system_probe_returns_valid_hardware_profile() {
    let probe = SystemProbe::new();
    let profile = probe.probe();

    assert!(profile.physical_cores >= 1);
    assert!(profile.logical_cores >= profile.physical_cores);
    assert!(profile.total_memory_bytes > 0);
    assert!(!profile.os.is_empty());
    assert!(!profile.arch.is_empty());
}

#[test]
fn compute_tier_classification_matches_host_capacity() {
    assert_eq!(
        make_profile(4, 2, 2, AcceleratorKind::CpuOnly).tier,
        ComputeTier::Edge
    );
    assert_eq!(
        make_profile(16, 10, 6, AcceleratorKind::CpuOnly).tier,
        ComputeTier::Laptop
    );
    assert_eq!(
        make_profile(32, 24, 8, AcceleratorKind::CpuOnly).tier,
        ComputeTier::Workstation
    );
    assert_eq!(
        make_profile(128, 96, 32, AcceleratorKind::Cuda).tier,
        ComputeTier::Server
    );
}

#[test]
fn live_scheduler_ranks_local_first_when_ram_is_ample_and_swaps_to_aws_under_pressure() {
    let backends = vec![
        backend_snap("local", EngineKind::Local, &["smollm2-135m-q4"]),
        backend_snap("aws", EngineKind::Aws, &[]),
    ];

    let mut aws = AwsConfig::default();
    aws.enabled = true;
    aws.access_key_id = Some("AKIA_TEST".to_string());
    aws.secret_access_key = Some("SECRET_TEST".to_string());
    aws.backend = AwsBackend::Bedrock;

    // Ample RAM + warm local light model -> local wins.
    let laptop = Arc::new(StaticProbe::new(make_profile(
        16,
        12,
        6,
        AcceleratorKind::CpuOnly,
    )));
    let scheduler = Scheduler::new(laptop, SchedulerConfig::default(), aws.clone());
    let light = ModelPresets::smollm2_135m_q4();
    let ranked = scheduler.rank_backends(light.spec(), 64, &backends);
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].target, ExecutionTarget::LocalCpu);
    assert_eq!(ranked[1].target, ExecutionTarget::AwsBedrock);

    // Constrained Edge RAM + large 8B model -> AWS wins automatically without mode changes!
    let edge = Arc::new(StaticProbe::new(make_profile(
        4,
        2,
        2,
        AcceleratorKind::CpuOnly,
    )));
    let edge_scheduler = Scheduler::new(edge, SchedulerConfig::default(), aws.clone());
    let large = ModelPresets::llama3_8b_q4();
    let placement = edge_scheduler
        .decide(large.spec(), 128, &backends)
        .expect("dynamic offload");
    assert_eq!(placement.target, ExecutionTarget::AwsBedrock);
    assert_eq!(placement.effective_model_id, "aws-claude-sonnet");

    // Switching soft goal to MaxQuality shifts preference to AWS while keeping local as backup.
    let mut quality_cfg = SchedulerConfig::default();
    quality_cfg.goal = OptimizationGoal::MaxQuality;
    let q_sched = Scheduler::new(
        Arc::new(StaticProbe::new(make_profile(16, 12, 6, AcceleratorKind::CpuOnly))),
        quality_cfg,
        aws,
    );
    let q_ranked = q_sched.rank_backends(light.spec(), 64, &backends);
    assert_eq!(q_ranked[0].target, ExecutionTarget::AwsBedrock);
    assert_eq!(q_ranked[1].target, ExecutionTarget::LocalCpu);
}

#[test]
fn live_scheduler_returns_error_when_no_backend_can_fit_model() {
    let probe = Arc::new(StaticProbe::new(make_profile(
        4,
        1,
        2,
        AcceleratorKind::CpuOnly,
    )));
    let scheduler = Scheduler::new(probe, SchedulerConfig::default(), AwsConfig::default());
    let large = ModelPresets::llama3_8b_q4();
    let only_local = vec![backend_snap("local", EngineKind::Local, &[])];

    let err = scheduler
        .decide(large.spec(), 64, &only_local)
        .expect_err("must reject when no backend can fit");
    assert!(err.to_string().contains("insufficient resources"));
}
