//! HuggingFace Hub integration: configuration and locally cached `HfSource`.

pub mod config;
pub mod source;

pub use config::HfConfig;
pub use source::HfSource;
