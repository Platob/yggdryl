//! HuggingFace Hub integration: configuration and locally cached `HfSource`.

pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod source;

pub use config::HfConfig;
#[cfg(not(target_arch = "wasm32"))]
pub use source::HfSource;
