//! AWS cloud integration: centralized configuration & TTL-cached credentials (`AwsContext`,
//! `AwsCredentialManager`), SigV4 signing (`AwsSigV4`), AWS URIs (`Arn`/`Arl`/`Ari`),
//! S3/Bedrock/SageMaker source (`AwsSource`), and remote inference engine (`AwsEngine`).

pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod credentials;
#[cfg(not(target_arch = "wasm32"))]
pub mod engine;
pub mod sigv4;
#[cfg(not(target_arch = "wasm32"))]
pub mod source;
pub mod uri;

pub use config::{
    AWS_NANOS_PER_SEC, AwsBackend, AwsConfig, AwsService, DEFAULT_AWS_CREDENTIAL_TTL_NS,
    DEFAULT_AWS_REFRESH_SKEW_NS,
};
#[cfg(not(target_arch = "wasm32"))]
pub use credentials::{
    AwsCacheStats, AwsContext, AwsCredentialManager, AwsCredentialSource, AwsCredentials,
    AwsProfileSettings, BaseAwsCredentialProvider, EcsContainerCredentialProvider,
    EnvCredentialProvider, ExplicitCredentialProvider, ImdsV2CredentialProvider,
    SharedProfileCredentialProvider, WebIdentityStsCredentialProvider, configure_global_aws,
    global_aws_context, load_aws_profile_settings, parse_aws_ini_profiles, parse_rfc3339_to_ns,
    parse_sts_xml_credentials,
};
#[cfg(not(target_arch = "wasm32"))]
pub use engine::AwsEngine;
pub use sigv4::AwsSigV4;
#[cfg(not(target_arch = "wasm32"))]
pub use source::AwsSource;
pub use uri::{Ari, Arl, Arn};
