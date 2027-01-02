//! AWS `BaseSource` supporting optimistic 0-HEAD multi-range S3 artifact downloads,
//! 64 KiB single-GET GGUF/Safetensors header probing (`probe_s3_model_header`),
//! `xxh3_64` fingerprinting & throughput telemetry (`S3ModelFetchProfile`), and live
//! 5-minute TTL-cached Bedrock / SageMaker catalog search.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::aws::bedrock::discover_aws_llm_models;
use crate::aws::error::AwsApiError;
use crate::aws::s3::{
    S3TransferConfig, execute_aws_arl_request, s3_read_bytes_optimized,
};
use crate::aws::{Arl, AwsConfig, AwsContext, AwsService};
use crate::cache::{BaseCache, CacheKey};
use crate::error::{Error, Result};
use crate::http::HttpMethod;
use crate::iceberg::monotonic_now_ns;
use crate::model::{ModelArtifact, ModelLocation, ModelSpec};
use crate::source::{
    BaseSource, DownloadProgress, ProgressCallback, RemoteModelInfo, ResolvedArtifact, SourceKind,
    SourceQuery,
};
use crate::xxhash::xxh3_64;

/// Size of the single-GET S3 model header probe (`64 KiB` = `65,536` bytes, `Range: bytes=0-65535`).
pub const S3_MODEL_HEADER_PROBE_BYTES: usize = 65_536;

/// Telemetry captured during S3 model header inspection and concurrent multi-range download.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct S3ModelFetchProfile {
    pub bucket: String,
    pub key: String,
    /// Elapsed nanoseconds spent probing/inspecting the 64 KiB model header.
    pub header_probe_ns: i64,
    /// Elapsed nanoseconds spent downloading full model bytes via `s3_read_bytes_optimized`.
    pub download_ns: i64,
    /// Total model artifact size in bytes.
    pub bytes_downloaded: u64,
    /// Effective download throughput in megabits per second (`Mbps`).
    pub throughput_mbps: f64,
    /// Full-file 64-bit XXH3 digest (`crate::xxhash::xxh3_64`).
    pub xxh3_64: u64,
    /// 64-bit XXH3 digest of the leading `<= 64 KiB` header window.
    pub header_xxh3_64: u64,
    /// Sniffed binary weight container format (`"gguf"`, `"safetensors"`, `"json"`), if recognized.
    pub detected_format: Option<String>,
    /// True when satisfied directly from local `BaseCache` with zero network I/O.
    pub from_cache: bool,
}

/// AWS cloud model source (S3 artifact sync + 64 KiB header probing + Bedrock / SageMaker discovery)
/// backed by the centralized TTL-cached `AwsContext`.
pub struct AwsSource {
    aws: Arc<AwsContext>,
    cache: Arc<dyn BaseCache>,
    transfer_config: S3TransferConfig,
    last_profile: RwLock<Option<S3ModelFetchProfile>>,
}

impl AwsSource {
    /// Creates a new `AwsSource` with its own `AwsContext` built from `config`.
    pub fn new(config: AwsConfig, cache: Arc<dyn BaseCache>) -> Result<Self> {
        Ok(Self::with_context(Arc::new(AwsContext::new(config)?), cache))
    }

    /// Creates a new `AwsSource` sharing an existing centralized `Arc<AwsContext>`.
    pub fn with_context(aws: Arc<AwsContext>, cache: Arc<dyn BaseCache>) -> Self {
        Self {
            aws,
            cache,
            transfer_config: S3TransferConfig::default(),
            last_profile: RwLock::new(None),
        }
    }

    /// Overrides the `S3TransferConfig` used for concurrent multi-range S3 weight downloads.
    pub fn with_transfer_config(mut self, transfer_config: S3TransferConfig) -> Self {
        self.transfer_config = transfer_config;
        self
    }

    /// Returns a reference to the shared `AwsContext`.
    pub fn aws_context(&self) -> &Arc<AwsContext> {
        &self.aws
    }

    /// Returns the most recent [`S3ModelFetchProfile`] recorded by this source, if any.
    pub fn last_fetch_profile(&self) -> Option<S3ModelFetchProfile> {
        self.last_profile.read().ok().and_then(|g| g.clone())
    }

    /// Computes the specialized AWS Resource Locator (`Arl`) for an S3 object.
    pub fn s3_object_arl(&self, bucket: &str, key: &str) -> Result<Arl> {
        let cfg = self.aws.config();
        Arl::s3_http_with_style(
            bucket,
            key,
            &cfg.region,
            cfg.endpoint_for(&AwsService::S3),
            cfg.s3_force_path_style,
        )
    }

    /// Fetches ONLY the leading `64 KiB` (`Range: bytes=0-65535`) of `s3://{bucket}/{key}` in
    /// **1 single `GET` round-trip (0 `HEAD`)** to inspect GGUF / Safetensors magic bytes,
    /// total object size from `Content-Range`, and the 64-bit `xxh3_64` header fingerprint!
    ///
    /// Returns `(header_bytes, total_object_bytes, header_xxh3_64)`.
    pub async fn probe_s3_model_header(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<(Vec<u8>, u64, u64)> {
        let t0 = monotonic_now_ns();
        let arl = Arl::s3(bucket, key);
        let range_hdr = format!("bytes=0-{}", S3_MODEL_HEADER_PROBE_BYTES - 1);
        let resp = execute_aws_arl_request(
            &self.aws,
            &arl,
            HttpMethod::Get,
            Bytes::new(),
            &[("range", range_hdr.as_str())],
        )
        .await?;

        if resp.status.as_u16() == 416
            && resp.headers.content_range().and_then(|cr| cr.total) == Some(0)
        {
            let empty = Vec::new();
            let fp = xxh3_64(&empty);
            return Ok((empty, 0, fp));
        }

        if !resp.is_success() {
            return Err(AwsApiError::from_http_response("s3", &resp).to_error());
        }

        let total_bytes = resp
            .headers
            .content_range()
            .and_then(|cr| cr.total)
            .or_else(|| resp.headers.content_length())
            .unwrap_or(resp.body.len() as u64);

        let slice_len = resp.body.len().min(S3_MODEL_HEADER_PROBE_BYTES);
        let header_bytes = resp.body[..slice_len].to_vec();
        let header_hash = xxh3_64(&header_bytes);
        let elapsed_ns = (monotonic_now_ns() - t0).max(1);

        if let Ok(mut guard) = self.last_profile.write() {
            *guard = Some(S3ModelFetchProfile {
                bucket: bucket.to_string(),
                key: key.to_string(),
                header_probe_ns: elapsed_ns,
                download_ns: 0,
                bytes_downloaded: header_bytes.len() as u64,
                throughput_mbps: compute_throughput_mbps(header_bytes.len() as u64, elapsed_ns),
                xxh3_64: header_hash,
                header_xxh3_64: header_hash,
                detected_format: detect_model_container_magic(&header_bytes),
                from_cache: false,
            });
        }

        Ok((header_bytes, total_bytes, header_hash))
    }

    /// Fetches an S3 object into the local `BaseCache` via optimistic 0-HEAD concurrent multi-range
    /// `s3_read_bytes_optimized`, recording [`S3ModelFetchProfile`] telemetry (`xxh3_64`, `throughput_mbps`,
    /// `download_ns`, `header_probe_ns`).
    pub async fn fetch_s3_object(
        &self,
        bucket: &str,
        object_key: &str,
        progress: Option<ProgressCallback>,
    ) -> Result<ResolvedArtifact> {
        let (resolved, _profile) = self
            .fetch_s3_object_with_profile(bucket, object_key, progress)
            .await?;
        Ok(resolved)
    }

    /// Fetches an S3 object into local `BaseCache` and returns both [`ResolvedArtifact`] and [`S3ModelFetchProfile`].
    pub async fn fetch_s3_object_with_profile(
        &self,
        bucket: &str,
        object_key: &str,
        progress: Option<ProgressCallback>,
    ) -> Result<(ResolvedArtifact, S3ModelFetchProfile)> {
        let cache_key: CacheKey = Arl::s3(bucket, object_key).into();
        if let Some(entry) = self.cache.get(&cache_key)? {
            let prof = S3ModelFetchProfile {
                bucket: bucket.to_string(),
                key: object_key.to_string(),
                header_probe_ns: 0,
                download_ns: 0,
                bytes_downloaded: entry.size_bytes,
                throughput_mbps: 0.0,
                xxh3_64: 0,
                header_xxh3_64: 0,
                detected_format: None,
                from_cache: true,
            };
            if let Ok(mut guard) = self.last_profile.write() {
                *guard = Some(prof.clone());
            }
            return Ok((
                ResolvedArtifact {
                    local_path: entry.local_path,
                    sha256: entry.sha256,
                    size_bytes: entry.size_bytes,
                    from_cache: true,
                },
                prof,
            ));
        }

        let arl = Arl::s3(bucket, object_key);
        let dl_start_ns = monotonic_now_ns();
        let data = s3_read_bytes_optimized(&self.aws, &arl, &self.transfer_config)
            .await
            .map_err(|e| Error::Source {
                source_name: "aws_s3".to_string(),
                message: format!("failed to fetch s3://{bucket}/{object_key}: {e}"),
            })?;
        let download_ns = (monotonic_now_ns() - dl_start_ns).max(1);

        let probe_start_ns = monotonic_now_ns();
        let hdr_end = data.len().min(S3_MODEL_HEADER_PROBE_BYTES);
        let header_slice = &data[..hdr_end];
        let header_xxh3_64 = xxh3_64(header_slice);
        let full_xxh3_64 = if hdr_end == data.len() {
            header_xxh3_64
        } else {
            xxh3_64(&data)
        };
        let detected_format = detect_model_container_magic(header_slice);
        let header_probe_ns = (monotonic_now_ns() - probe_start_ns).max(1);

        let downloaded = data.len() as u64;
        if let Some(cb) = &progress {
            cb(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: Some(downloaded),
            });
        }

        let target_path = self.cache.target_path(&cache_key);
        let temp_path = target_path.with_extension(format!("part.{}", uuid::Uuid::new_v4()));

        // Optimistic file create: only create parent folders on NotFound!
        let mut file = match tokio::fs::File::create(&temp_path).await {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = temp_path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::File::create(&temp_path).await?
            }
            Err(e) => return Err(Error::Io(e)),
        };

        file.write_all(&data).await?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        let sha256 = hex::encode(Sha256::digest(&data));
        let entry =
            self.cache
                .commit_file(&cache_key, &temp_path, sha256, downloaded, None)?;

        let profile = S3ModelFetchProfile {
            bucket: bucket.to_string(),
            key: object_key.to_string(),
            header_probe_ns,
            download_ns,
            bytes_downloaded: downloaded,
            throughput_mbps: compute_throughput_mbps(downloaded, download_ns),
            xxh3_64: full_xxh3_64,
            header_xxh3_64,
            detected_format,
            from_cache: false,
        };
        if let Ok(mut guard) = self.last_profile.write() {
            *guard = Some(profile.clone());
        }

        Ok((
            ResolvedArtifact {
                local_path: entry.local_path,
                sha256: entry.sha256,
                size_bytes: entry.size_bytes,
                from_cache: false,
            },
            profile,
        ))
    }
}

#[async_trait]
impl BaseSource for AwsSource {
    fn kind(&self) -> SourceKind {
        SourceKind::AwsBedrock
    }

    fn name(&self) -> &str {
        "aws"
    }

    fn supports(&self, spec: &ModelSpec) -> bool {
        matches!(
            spec.location,
            ModelLocation::AwsS3 { .. }
                | ModelLocation::AwsBedrock { .. }
                | ModelLocation::AwsSageMaker { .. }
        )
    }

    async fn resolve(
        &self,
        spec: &ModelSpec,
        progress: Option<ProgressCallback>,
    ) -> Result<ModelArtifact> {
        match &spec.location {
            ModelLocation::AwsS3 {
                bucket,
                key,
                tokenizer_key,
            } => {
                let (weights, _weights_prof) = self
                    .fetch_s3_object_with_profile(bucket, key, progress)
                    .await?;
                let (tok_path, tok_cached) = if let Some(tk) = tokenizer_key {
                    let t = self.fetch_s3_object(bucket, tk, None).await?;
                    (Some(t.local_path), t.from_cache)
                } else {
                    (None, true)
                };
                Ok(ModelArtifact {
                    spec: spec.clone(),
                    weights_path: Some(weights.local_path),
                    tokenizer_path: tok_path,
                    from_cache: weights.from_cache && tok_cached,
                })
            }
            ModelLocation::AwsBedrock { .. } | ModelLocation::AwsSageMaker { .. } => {
                if !self.aws.is_ready() {
                    return Err(Error::Config(format!(
                        "AWS credentials or endpoint override required to resolve '{}'",
                        spec.id
                    )));
                }
                Ok(ModelArtifact {
                    spec: spec.clone(),
                    weights_path: None,
                    tokenizer_path: None,
                    from_cache: true,
                })
            }
            _ => Err(Error::Source {
                source_name: "aws".to_string(),
                message: format!("model '{}' is not an AWS location", spec.id),
            }),
        }
    }

    async fn search(&self, query: &SourceQuery) -> Result<Vec<RemoteModelInfo>> {
        let mut catalog: Vec<RemoteModelInfo> = Vec::new();
        if self.aws.is_ready() {
            if let Ok(live_specs) = discover_aws_llm_models(&self.aws).await {
                for spec in live_specs {
                    let source = spec.location.source_kind();
                    let backend_tag = match source {
                        SourceKind::AwsSageMaker => "sagemaker",
                        _ => "bedrock",
                    };
                    catalog.push(RemoteModelInfo {
                        id: spec.id,
                        source,
                        files: vec![],
                        downloads: None,
                        tags: vec![backend_tag.to_string(), spec.family.to_string()],
                    });
                }
            }
        }

        if catalog.is_empty() {
            catalog = vec![
                RemoteModelInfo {
                    id: "eu.amazon.nova-micro-v1:0".to_string(),
                    source: SourceKind::AwsBedrock,
                    files: vec![],
                    downloads: None,
                    tags: vec![
                        "bedrock".to_string(),
                        "nova".to_string(),
                        "micro".to_string(),
                        "cheapest".to_string(),
                    ],
                },
                RemoteModelInfo {
                    id: "anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
                    source: SourceKind::AwsBedrock,
                    files: vec![],
                    downloads: None,
                    tags: vec![
                        "bedrock".to_string(),
                        "claude".to_string(),
                        "fast".to_string(),
                    ],
                },
                RemoteModelInfo {
                    id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
                    source: SourceKind::AwsBedrock,
                    files: vec![],
                    downloads: None,
                    tags: vec![
                        "bedrock".to_string(),
                        "claude".to_string(),
                        "reasoning".to_string(),
                    ],
                },
                RemoteModelInfo {
                    id: "amazon.nova-lite-v1:0".to_string(),
                    source: SourceKind::AwsBedrock,
                    files: vec![],
                    downloads: None,
                    tags: vec!["bedrock".to_string(), "nova".to_string()],
                },
            ];
        }

        let needle = query.search.to_ascii_lowercase();
        let limit = if query.limit == 0 { 20 } else { query.limit };
        Ok(catalog
            .into_iter()
            .filter(|m| {
                needle.is_empty()
                    || m.id.to_ascii_lowercase().contains(&needle)
                    || m.tags.iter().any(|t| t.to_ascii_lowercase().contains(&needle))
            })
            .take(limit)
            .collect())
    }
}

fn compute_throughput_mbps(bytes: u64, elapsed_ns: i64) -> f64 {
    if bytes == 0 || elapsed_ns <= 0 {
        return 0.0;
    }
    let bits = (bytes as f64) * 8.0;
    let secs = (elapsed_ns as f64) / 1_000_000_000.0;
    (bits / 1_000_000.0) / secs
}

fn detect_model_container_magic(header: &[u8]) -> Option<String> {
    if header.starts_with(b"GGUF") {
        return Some("gguf".to_string());
    }
    if header.len() >= 9 {
        let json_hdr_len = u64::from_le_bytes([
            header[0], header[1], header[2], header[3], header[4], header[5], header[6], header[7],
        ]);
        if (2..100_000_000).contains(&json_hdr_len) && header[8] == b'{' {
            return Some("safetensors".to_string());
        }
    }
    if header.first().copied() == Some(b'{') {
        return Some("json".to_string());
    }
    None
}
