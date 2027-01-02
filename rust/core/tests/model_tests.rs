//! Isolated tests for `yggdryl::model` (`Model`, `ModelPresets`, `ModelRegistry`).

use std::sync::Arc;

use yggdryl::hardware::{AcceleratorKind, ComputeTier, HardwareProfile};
use yggdryl::model::{
    BaseModel, Model, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelPresets,
    ModelRegistry, ModelSpec,
};
use yggdryl::source::SourceKind;

#[test]
fn preset_models_expose_expected_metadata_urn_and_memory_estimates() {
    let smol = ModelPresets::smollm2_135m_q4();
    assert_eq!(smol.id(), "smollm2-135m-q4");
    assert_eq!(smol.family(), &ModelFamily::SmolLm);
    assert_eq!(smol.precision(), ModelPrecision::Q4_0);
    assert_eq!(smol.location().source_kind(), SourceKind::Hf);
    assert_eq!(
        smol.spec().urn().to_string(),
        "urn:yggdryl:model:smollm:smollm2-135m-q4"
    );
    assert!(!smol.is_remote_only());
    assert!(smol.estimated_memory_bytes() < 300 * 1024 * 1024);

    let aws = ModelPresets::aws_claude_haiku();
    assert!(aws.is_remote_only());
    assert_eq!(aws.estimated_memory_bytes(), 0);
    assert_eq!(aws.location().source_kind(), SourceKind::AwsBedrock);
}

#[test]
fn registry_supports_custom_model_registration_and_hardware_recommendation() {
    let registry = ModelRegistry::with_presets();
    assert!(registry.list().len() >= 6);

    let custom = Model::new(ModelSpec {
        id: "custom-s3-tiny".to_string(),
        display_name: "Custom S3 Tiny".to_string(),
        family: ModelFamily::Llama,
        precision: ModelPrecision::Q4KM,
        params_millions: 100,
        location: ModelLocation::AwsS3 {
            bucket: "my-bucket".to_string(),
            key: "models/tiny.gguf".to_string(),
            tokenizer_key: Some("models/tokenizer.json".to_string()),
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities::default(),
    });
    registry.register(Arc::new(custom));
    assert!(registry.get("custom-s3-tiny").is_ok());

    const GIB: u64 = 1024 * 1024 * 1024;
    let workstation = HardwareProfile {
        os: "windows".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Workstation CPU".to_string(),
        physical_cores: 8,
        logical_cores: 16,
        total_memory_bytes: 32 * GIB,
        available_memory_bytes: 20 * GIB,
        accelerator: AcceleratorKind::CpuOnly,
        gpu_vram_bytes: None,
        tier: ComputeTier::Workstation,
    };
    let rec = registry
        .recommend_for_hardware(&workstation, 0.2, false)
        .expect("recommendation");
    assert_eq!(rec.id, "llama3-8b-q4");

    let tiny_edge = HardwareProfile {
        total_memory_bytes: GIB,
        available_memory_bytes: 128 * 1024 * 1024,
        tier: ComputeTier::Edge,
        ..workstation
    };
    let cloud_rec = registry
        .recommend_for_hardware(&tiny_edge, 0.2, true)
        .expect("cloud recommendation");
    assert!(cloud_rec.location.is_remote_endpoint());
}
