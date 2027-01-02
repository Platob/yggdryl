//! AWS cloud integration:
//! - Explicit structured XML & REST-JSON API error decoder (`AwsApiError`, `AwsErrorKind`)
//! - Centralized configuration & TTL-cached credentials (`AwsContext`, `AwsCredentialManager`, `aws_context_for_overrides`)
//! - AWS IAM Users, Roles, Policies CRUD & Least-Privilege Auto-Configurator (`IamClient`, `NothingPublic` explicit `Deny`)
//! - AWS IAM Identity Center (SSO) PKCE Loopback Redirect, Device Code, Token Refresh & STS `AssumeRole` (`sso`)
//! - SigV4 signing (`AwsSigV4`) & AWS URIs (`Arn`/`Arl`/`Ari`, `AwsUriOverrides`)
//! - Optimistic 0-HEAD S3 Multipart Upload & parallel range reads (`s3`) + `< 65 KB` Amazon S3 Tables (`s3tables`)
//! - Live 5-minute TTL-cached Bedrock & SageMaker catalog discovery (`BedrockClient`, `discover_aws_llm_models`, `pick_cheapest_bedrock_model`)
//! - 64 KiB S3 model header probing (`AwsSource`) & remote inference engine (`AwsEngine`).

#[cfg(not(target_arch = "wasm32"))]
pub mod bedrock;
pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod credentials;
#[cfg(not(target_arch = "wasm32"))]
pub mod engine;
pub mod error;
#[cfg(not(target_arch = "wasm32"))]
pub mod iam;
#[cfg(not(target_arch = "wasm32"))]
pub mod s3;
#[cfg(not(target_arch = "wasm32"))]
pub mod s3tables;
pub mod sigv4;
#[cfg(not(target_arch = "wasm32"))]
pub mod source;
#[cfg(not(target_arch = "wasm32"))]
pub mod sso;
pub mod uri;

#[cfg(not(target_arch = "wasm32"))]
pub use bedrock::{
    BEDROCK_DISCOVERY_CACHE_TTL_NS, BedrockClient, BedrockFoundationModel, BedrockInferenceProfile,
    BedrockInferenceProfileModel, SageMakerEndpointSummary, clear_aws_model_discovery_cache,
    discover_aws_llm_models, fallback_bedrock_region_for, pick_cheapest_bedrock_model,
    resolve_bedrock_region_and_model_id,
};
pub use config::{
    AWS_NANOS_PER_SEC, AwsBackend, AwsConfig, AwsService, DEFAULT_AWS_CREDENTIAL_TTL_NS,
    DEFAULT_AWS_REFRESH_SKEW_NS, DEFAULT_AWS_REGION,
};
#[cfg(not(target_arch = "wasm32"))]
pub use credentials::{
    AssumeRoleCredentialProvider, AwsCacheStats, AwsContext, AwsCredentialManager,
    AwsCredentialSource, AwsCredentials, AwsProfileSettings, BaseAwsCredentialProvider,
    EcsContainerCredentialProvider, EnvCredentialProvider, ExplicitCredentialProvider,
    ImdsV2CredentialProvider, SharedProfileCredentialProvider, SsoCredentialProvider,
    WebIdentityStsCredentialProvider, aws_context_for_overrides, clear_aws_override_context_cache,
    configure_global_aws, global_aws_context, list_aws_profiles, load_aws_profile_settings,
    parse_aws_ini_profiles, parse_aws_ini_sso_sessions, parse_rfc3339_to_ns,
    parse_sts_xml_credentials,
};
#[cfg(not(target_arch = "wasm32"))]
pub use engine::AwsEngine;
pub use error::{
    AwsApiError, AwsErrorKind, ensure_aws_response_success, extract_unauthorized_iam_action,
    normalize_aws_error_code,
};
#[cfg(not(target_arch = "wasm32"))]
pub use iam::{
    AWS_IAM_API_VERSION, AWS_IAM_SIGNING_REGION, DEFAULT_YGGDRYL_INLINE_POLICY_NAME,
    IamAccessKeyMetadata, IamAttachedPolicy, IamClient, IamManagedPolicy,
    IamPermissionEnsureReport, IamRole, IamUser, build_yggdryl_least_privilege_policy,
    merge_yggdryl_policy_non_destructive, nothing_public_deny_statement,
};
#[cfg(not(target_arch = "wasm32"))]
pub use s3::{
    AWS_S3_MIN_MULTIPART_BYTES, DEFAULT_S3_MULTIPART_BYTES, S3ObjectMeta, S3PutReport,
    S3TransferConfig, StsCallerIdentity, aws_http_session, cached_s3_bucket_region,
    clear_s3_bucket_region_cache, execute_aws_arl_request, record_s3_bucket_region,
    s3_create_bucket_if_missing, s3_delete_objects_batch, s3_get_range, s3_head_object,
    s3_read_bytes_optimized, s3_write_bytes_optimized, s3_write_bytes_with_headers,
    s3_write_stream_optimized, sts_get_caller_identity,
};
#[cfg(not(target_arch = "wasm32"))]
pub use s3tables::{
    AwsStorageValidationOptions, AwsStorageValidationReport, S3TableBucketSummary, S3TableDetail,
    S3TableMetadataLocation, S3TableNamespaceSummary, S3TableSummary, S3TablesClient,
    arrow_schema_to_s3tables_iceberg_metadata, validate_aws_storage,
};
pub use sigv4::AwsSigV4;
#[cfg(not(target_arch = "wasm32"))]
pub use source::{AwsSource, S3_MODEL_HEADER_PROBE_BYTES, S3ModelFetchProfile};
#[cfg(not(target_arch = "wasm32"))]
pub use sso::{
    SsoAccountInfo, SsoCachedToken, SsoDeviceAuthorization, SsoPkceLoginFlow, SsoRoleInfo,
    find_fresh_sso_cached_token_sync, load_or_refresh_sso_token, pkce_code_challenge_s256,
    save_sso_cached_token, sso_get_role_credentials, sso_get_role_credentials_with_config,
    sso_list_account_roles, sso_list_account_roles_with_config, sso_list_accounts,
    sso_list_accounts_with_config, sso_poll_device_token, sso_start_device_authorization,
    sts_assume_role,
};
pub use uri::{Ari, Arl, Arn, AwsUriOverrides};
