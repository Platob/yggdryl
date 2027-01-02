//! AWS cloud integration: centralized configuration & TTL-cached credentials (`AwsContext`,
//! `AwsCredentialManager`), SigV4 signing (`AwsSigV4`), AWS URIs (`Arn`/`Arl`/`Ari`),
//! High-throughput S3 Multipart Upload & parallel range reads (`s3`), Amazon S3 Tables (`s3tables`),
//! S3/Bedrock/SageMaker source (`AwsSource`), and remote inference engine (`AwsEngine`).

pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod credentials;
#[cfg(not(target_arch = "wasm32"))]
pub mod engine;
#[cfg(not(target_arch = "wasm32"))]
pub mod s3;
#[cfg(not(target_arch = "wasm32"))]
pub mod s3tables;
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
#[cfg(not(target_arch = "wasm32"))]
pub use s3::{
    AWS_S3_MIN_MULTIPART_BYTES, DEFAULT_S3_MULTIPART_BYTES, S3ObjectMeta, S3PutReport,
    S3TransferConfig, StsCallerIdentity, aws_http_session, cached_s3_bucket_region,
    clear_s3_bucket_region_cache, execute_aws_arl_request, record_s3_bucket_region,
    s3_create_bucket_if_missing, s3_delete_objects_batch, s3_get_range, s3_head_object,
    s3_read_bytes_optimized, s3_write_bytes_optimized, s3_write_stream_optimized,
    sts_get_caller_identity,
};
#[cfg(not(target_arch = "wasm32"))]
pub use s3tables::{
    AwsStorageValidationOptions, AwsStorageValidationReport, S3TableBucketSummary, S3TableDetail,
    S3TableMetadataLocation, S3TableNamespaceSummary, S3TableSummary, S3TablesClient,
    validate_aws_storage,
};
pub use sigv4::AwsSigV4;
#[cfg(not(target_arch = "wasm32"))]
pub use source::AwsSource;
pub use uri::{Ari, Arl, Arn};
