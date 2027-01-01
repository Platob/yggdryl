//! AWS cloud integration: configuration, SigV4 signing, AWS URI (`Arn`/`Arl`/`Ari`), source, and engine.

pub mod config;
pub mod engine;
pub mod sigv4;
pub mod source;
pub mod uri;

pub use config::{AwsBackend, AwsConfig};
pub use engine::AwsEngine;
pub use sigv4::AwsSigV4;
pub use source::AwsSource;
pub use uri::{Ari, Arl, Arn};
