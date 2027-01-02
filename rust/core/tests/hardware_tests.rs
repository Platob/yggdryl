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

    let aws = AwsConfig {
        enabled: true,
        access_key_id: Some("AKIA_TEST".to_string()),
        secret_access_key: Some("SECRET_TEST".to_string()),
        backend: AwsBackend::Bedrock,
        ..Default::default()
    };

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
    let quality_cfg = SchedulerConfig {
        goal: OptimizationGoal::MaxQuality,
        ..Default::default()
    };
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

#[test]
fn device_topology_discovery_unified_memory_and_scheduler_moe_scaling() {
    use yggdryl::hardware::{DeviceTopology, PhysicalStoreKind};

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    // 1. Live host discovery populates HostRam and VolumeSsd with 64-bit nanosecond timestamps.
    let live = DeviceTopology::discover();
    assert!(live.sampled_at_ns > 0);
    assert!(live.store(PhysicalStoreKind::HostRam).is_some());
    assert!(live.store(PhysicalStoreKind::VolumeSsd).is_some());
    assert!(live.host_ram_available_bytes() > 0);

    // 2. nvidia-smi CSV MiB parser converts MiB -> bytes deterministically.
    assert_eq!(
        SystemProbe::parse_nvidia_smi_vram_bytes("24564\n"),
        Some(24564 * MIB)
    );
    assert_eq!(
        SystemProbe::parse_nvidia_smi_vram_bytes("8192\n24576\n"),
        Some(24576 * MIB)
    );
    assert_eq!(SystemProbe::parse_nvidia_smi_vram_bytes(""), None);

    // 3. Apple Silicon unified memory grants 75% wired GPU pool without double-counting fast RAM.
    let apple = DeviceTopology::synthetic_apple_silicon(
        "Apple M3 Max",
        64 * GIB,
        56 * GIB,
        400.0,
        1024 * GIB,
        6.5,
    );
    assert!(apple.is_unified_memory);
    assert!(apple.profile.is_unified_memory());
    assert_eq!(apple.device_vram_available_bytes(), 48 * GIB);
    assert_eq!(apple.host_ram_available_bytes(), 56 * GIB);
    // Unified memory must NOT sum 48 GiB + 56 GiB!
    assert_eq!(apple.effective_fast_pool_bytes(), 56 * GIB);
    let ram_to_vram = apple
        .links
        .iter()
        .find(|l| l.from_store_id == "ram0" && l.to_store_id == "vram0")
        .expect("unified link");
    assert!(ram_to_vram.zero_copy_shared);

    // 4. Discrete 24 GiB GPU + 32 GiB RAM sums independent VRAM + HostRam pools, and active device filtering works.
    let discrete = DeviceTopology::synthetic_discrete_gpu(
        "RTX 4090",
        24 * GIB,
        936.0,
        32 * GIB,
        28 * GIB,
        68.0,
        24.0,
        1024 * GIB,
        7.0,
    );
    assert!(!discrete.is_unified_memory);
    assert_eq!(discrete.effective_fast_pool_bytes(), 52 * GIB);

    let cpu_filtered = discrete.with_active_devices(Some(&["cpu".to_string()]));
    assert_eq!(cpu_filtered.device_vram_available_bytes(), 0);
    assert_eq!(cpu_filtered.host_ram_available_bytes(), 28 * GIB);

    // 5. Scheduler scales Workstation/Server context up to 64K/128K, exposes topology & placement helpers,
    //    and admits sparse MoE via minimum_resident_bytes even when total MoE weights exceed available RAM!
    let probe = Arc::new(StaticProbe::new(HardwareProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Workstation 16G".to_string(),
        physical_cores: 8,
        logical_cores: 16,
        total_memory_bytes: 24 * GIB,
        available_memory_bytes: 12 * GIB,
        accelerator: AcceleratorKind::CpuOnly,
        gpu_vram_bytes: None,
        tier: ComputeTier::Workstation,
    }));
    let sched_cfg = SchedulerConfig {
        goal: OptimizationGoal::LowCost,
        ram_safety_headroom: 0.15,
        cpu_thread_ratio: 0.75,
        max_context_tokens: 131_072,
    };
    let scheduler = Scheduler::new(probe, sched_cfg, AwsConfig::default());
    assert_eq!(scheduler.topology().host_ram_available_bytes(), 12 * GIB);
    let budget = scheduler.compute_budget(&scheduler.hardware_profile());
    assert!(
        budget.recommended_context_tokens >= 32_768,
        "Workstation context should scale beyond old 8192 hard clamp (got {})",
        budget.recommended_context_tokens
    );

    let moe_30b = ModelPresets::qwen3_30b_a3b_q4();
    assert!(moe_30b.spec().total_weight_bytes() > 12 * GIB);
    assert!(moe_30b.spec().minimum_resident_bytes() < 4 * GIB);
    let local_plan = scheduler.plan_local_placement(moe_30b.spec());
    assert!(local_plan.is_runnable());

    let local_snap = backend_snap("local", EngineKind::Local, &[]);
    let decision = scheduler
        .decide(moe_30b.spec(), 2048, &[local_snap])
        .expect("sparse MoE should be admitted via 3-tier resident floor");
    assert_eq!(decision.backend_name, "local");
}

#[test]
fn tiered_placement_planner_3tier_modes_kv_quantization_and_recommendations() {
    use yggdryl::hardware::{
        BasePlacementPlanner, DeviceTopology, PlacementMode, TieredPlacementPlanner,
        format_context_tokens,
    };
    use yggdryl::model::{KvCachePrecision, ModelSpec};

    const GIB: u64 = 1024 * 1024 * 1024;

    let planner = TieredPlacementPlanner::default();
    assert_eq!(format_context_tokens(65_536), "64K");
    assert_eq!(format_context_tokens(262_144), "256K");

    let gpu_8g_ram_32g = DeviceTopology::synthetic_discrete_gpu(
        "RTX 4060 8GB",
        8 * GIB,
        272.0,
        32 * GIB,
        28 * GIB,
        64.0,
        16.0,
        2048 * GIB,
        7.0,
    );
    let gpu_24g_ram_32g = DeviceTopology::synthetic_discrete_gpu(
        "RTX 4090 24GB",
        24 * GIB,
        936.0,
        32 * GIB,
        28 * GIB,
        72.0,
        24.0,
        2048 * GIB,
        7.0,
    );
    let cpu_32g = DeviceTopology::synthetic_cpu_only(32 * GIB, 28 * GIB, 64.0, 1024 * GIB, 5.0);

    // 1. Dense 8B Q4 (~4.8 GB) on 24 GiB GPU -> WholeInDevice at full interactive speed.
    let qwen3_8b_q4 = ModelPresets::qwen3_8b_q4();
    let plan_8b_24g = planner.plan_model(&gpu_24g_ram_32g, qwen3_8b_q4.spec());
    assert_eq!(plan_8b_24g.mode, PlacementMode::WholeInDevice);
    assert_eq!(plan_8b_24g.host_ram_bytes, 0);
    assert_eq!(plan_8b_24g.ssd_streamed_bytes, 0);
    assert!(plan_8b_24g.usable_interactive);
    assert!(plan_8b_24g.estimated_decode_tok_per_sec > 50.0);

    // 2. Dense 8B Q4 (128K native context) on 8 GiB GPU -> WholeInDevice with negotiated KV precision/context.
    let plan_8b_8g = planner.plan_model(&gpu_8g_ram_32g, qwen3_8b_q4.spec());
    assert_eq!(plan_8b_8g.mode, PlacementMode::WholeInDevice);
    assert!(
        plan_8b_8g.kv_precision != KvCachePrecision::Fp16
            || plan_8b_8g.served_context_tokens < plan_8b_8g.native_context_tokens,
        "8 GiB VRAM cannot fit 4.8 GB weights + 16 GiB FP16 128K KV without KV quantization/context negotiation"
    );

    // 3. Sparse 30B-A3B MoE Q4 (~18.3 GB total, 256K native ctx) on 24 GiB GPU -> WholeInDevice with negotiated context.
    let moe_30b_q4 = ModelPresets::qwen3_30b_a3b_q4();
    let plan_30b_24g = planner.plan_model(&gpu_24g_ram_32g, moe_30b_q4.spec());
    assert_eq!(plan_30b_24g.mode, PlacementMode::WholeInDevice);
    assert!(plan_30b_24g.served_context_tokens.is_power_of_two());
    assert!(plan_30b_24g.served_context_tokens < plan_30b_24g.native_context_tokens);
    assert!(plan_30b_24g.context_window_label().ends_with(" of 256K"));

    // Verify exact "64K of 256K" label on a 21 GiB GPU budget.
    let gpu_21g = DeviceTopology::synthetic_discrete_gpu(
        "21G Partition",
        21 * GIB,
        600.0,
        32 * GIB,
        28 * GIB,
        64.0,
        24.0,
        1024 * GIB,
        6.0,
    );
    let plan_64k_of_256k = planner.plan_model(&gpu_21g, moe_30b_q4.spec());
    assert_eq!(plan_64k_of_256k.context_window_label(), "64K of 256K");

    // 4. Sparse 30B-A3B MoE Q4 (~18.3 GB) on 8 GiB GPU + 32 GiB RAM -> DevicePlusHostRam!
    let plan_30b_8g = planner.plan_model(&gpu_8g_ram_32g, moe_30b_q4.spec());
    assert_eq!(plan_30b_8g.mode, PlacementMode::DevicePlusHostRam);
    assert!(plan_30b_8g.vram_bytes > 0);
    assert!(plan_30b_8g.host_ram_bytes > 0);
    assert_eq!(plan_30b_8g.ssd_streamed_bytes, 0);

    // 5. Sparse 30B-A3B MoE Q4 on CPU-only 32 GiB RAM -> StreamedFromRam!
    let plan_30b_cpu = planner.plan_model(&cpu_32g, moe_30b_q4.spec());
    assert_eq!(plan_30b_cpu.mode, PlacementMode::StreamedFromRam);
    assert_eq!(plan_30b_cpu.vram_bytes, 0);
    assert!(plan_30b_cpu.host_ram_bytes > 0);
    assert_eq!(plan_30b_cpu.ssd_streamed_bytes, 0);

    // 6. Ultra-sparse 235B-A22B & 671B-A37B MoE on 24 GiB GPU + 32 GiB RAM + 2 TiB NVMe -> StreamedFromSsd!
    let moe_235b = ModelPresets::qwen3_235b_a22b_q4();
    let plan_235b = planner.plan_model(&gpu_24g_ram_32g, moe_235b.spec());
    assert_eq!(plan_235b.mode, PlacementMode::StreamedFromSsd);
    assert!(plan_235b.ssd_streamed_bytes > 50 * GIB);

    let moe_671b = ModelPresets::deepseek_v3_671b_a37b_q4();
    let plan_671b = planner.plan_model(&gpu_24g_ram_32g, moe_671b.spec());
    assert_eq!(plan_671b.mode, PlacementMode::StreamedFromSsd);
    assert!(plan_671b.ssd_streamed_bytes > 200 * GIB);

    // Dense 70B Q4 (~42.3 GB) cannot stream experts from SSD on 8 GiB GPU + 16 GiB RAM -> Unfit!
    let tight_host = DeviceTopology::synthetic_discrete_gpu(
        "8G+16G",
        8 * GIB,
        300.0,
        16 * GIB,
        12 * GIB,
        48.0,
        16.0,
        512 * GIB,
        5.0,
    );
    let dense_70b = ModelPresets::llama33_70b_q4();
    let plan_70b_tight = planner.plan_model(&tight_host, dense_70b.spec());
    assert!(matches!(plan_70b_tight.mode, PlacementMode::Unfit { .. }));

    // 7. `recommend_models` ranks usable (>= 10 tok/s) models by intelligence_index and deduplicates quant ladders!
    let catalog: Vec<ModelSpec> = ModelPresets::extended_all()
        .into_iter()
        .map(|m| m.into_spec())
        .collect();
    let recs = planner.recommend_models(&gpu_24g_ram_32g, &catalog);
    assert!(!recs.is_empty());
    assert!(recs[0].plan.usable_interactive);
    assert!(recs[0].plan.estimated_decode_tok_per_sec >= 10.0);

    let qwen3_8b_entries: Vec<&ModelSpec> = recs
        .iter()
        .map(|r| &r.spec)
        .filter(|s| s.id.starts_with("qwen3-8b-"))
        .collect();
    assert_eq!(qwen3_8b_entries.len(), 1);
    assert_eq!(qwen3_8b_entries[0].id, "qwen3-8b-q8");
}
