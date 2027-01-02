//! Registry managing polymorphic `BaseModel` objects with hardware-aware recommendation.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use crate::error::{Error, Result};
use crate::hardware::HardwareProfile;
use crate::model::{BaseModel, ModelPresets, ModelSpec};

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

    /// Looks up a registered model by ID (permissively trims whitespace and falls back to case-insensitive match).
    pub fn get(&self, model_id: &str) -> Result<Arc<dyn BaseModel>> {
        let trimmed = model_id.trim();
        let guard = self
            .models
            .read()
            .map_err(|_| Error::Config("model registry lock poisoned".to_string()))?;
        if let Some(exact) = guard.get(trimmed) {
            return Ok(Arc::clone(exact));
        }
        guard
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
            .map(|(_, v)| Arc::clone(v))
            .ok_or_else(|| Error::ModelNotFound(trimmed.to_string()))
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
