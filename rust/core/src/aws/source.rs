//! AWS `BaseSource` supporting S3 local-cached artifacts plus Bedrock/SageMaker descriptors.

use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::ETAG;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::aws::{Arl, AwsConfig, AwsContext, AwsService};
use crate::cache::{BaseCache, CacheKey};
use crate::error::{Error, Result};
use crate::model::{ModelArtifact, ModelLocation, ModelSpec};
use crate::source::{
    BaseSource, DownloadProgress, ProgressCallback, RemoteModelInfo, ResolvedArtifact, SourceKind,
    SourceQuery,
};

/// AWS cloud model source (S3 artifact sync + Bedrock / SageMaker metadata resolution)
/// backed by the centralized TTL-cached `AwsContext`.
pub struct AwsSource {
    aws: Arc<AwsContext>,
    cache: Arc<dyn BaseCache>,
}

impl AwsSource {
    /// Creates a new `AwsSource` with its own `AwsContext` built from `config`.
    pub fn new(config: AwsConfig, cache: Arc<dyn BaseCache>) -> Result<Self> {
        Ok(Self {
            aws: Arc::new(AwsContext::new(config)?),
            cache,
        })
    }

    /// Creates a new `AwsSource` sharing an existing centralized `Arc<AwsContext>`.
    pub fn with_context(aws: Arc<AwsContext>, cache: Arc<dyn BaseCache>) -> Self {
        Self { aws, cache }
    }

    /// Returns a reference to the shared `AwsContext`.
    pub fn aws_context(&self) -> &Arc<AwsContext> {
        &self.aws
    }

    /// Computes the specialized AWS Resource Locator (`Arl`) for an S3 object.
    pub fn s3_object_arl(&self, bucket: &str, key: &str) -> Result<Arl> {
        let cfg = self.aws.config();
        Arl::s3_http(bucket, key, &cfg.region, cfg.endpoint_for(&AwsService::S3))
    }

    /// Fetches an S3 object into the local `BaseCache` with zero-retransfer cache hits
    /// and TTL-cached SigV4 credentials.
    pub async fn fetch_s3_object(
        &self,
        bucket: &str,
        object_key: &str,
        progress: Option<ProgressCallback>,
    ) -> Result<ResolvedArtifact> {
        let cache_key: CacheKey = Arl::s3(bucket, object_key).into();
        if let Some(entry) = self.cache.get(&cache_key)? {
            return Ok(ResolvedArtifact {
                local_path: entry.local_path,
                sha256: entry.sha256,
                size_bytes: entry.size_bytes,
                from_cache: true,
            });
        }

        let arl = self.s3_object_arl(bucket, object_key)?;
        let mut req = self.aws.client().get(arl.to_string());

        if let Some(hmap) = self
            .aws
            .sign_uri_headers(&AwsService::S3, "GET", &arl, None, &[], &[])
            .await?
        {
            req = req.headers(hmap);
        }

        let response = req.send().await.map_err(|e| Error::Source {
            source_name: "aws_s3".to_string(),
            message: format!("failed to fetch s3://{bucket}/{object_key}: {e}"),
        })?;

        if !response.status().is_success() {
            return Err(Error::Source {
                source_name: "aws_s3".to_string(),
                message: format!(
                    "HTTP {} fetching s3://{bucket}/{object_key}",
                    response.status()
                ),
            });
        }

        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string());
        let total_bytes = response.content_length();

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

        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut stream = response.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(err) => {
                    let _ = tokio::fs::remove_file(&temp_path).await;
                    return Err(Error::Source {
                        source_name: "aws_s3".to_string(),
                        message: format!("stream error downloading {object_key}: {err}"),
                    });
                }
            };
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            downloaded += chunk.len() as u64;
            if let Some(cb) = &progress {
                cb(DownloadProgress {
                    downloaded_bytes: downloaded,
                    total_bytes,
                });
            }
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        let sha256 = hex::encode(hasher.finalize());
        let entry = self
            .cache
            .commit_file(&cache_key, &temp_path, sha256, downloaded, etag)?;

        Ok(ResolvedArtifact {
            local_path: entry.local_path,
            sha256: entry.sha256,
            size_bytes: entry.size_bytes,
            from_cache: false,
        })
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
                let weights = self.fetch_s3_object(bucket, key, progress).await?;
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
        let catalog = vec![
            RemoteModelInfo {
                id: "anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
                source: SourceKind::AwsBedrock,
                files: vec![],
                downloads: None,
                tags: vec!["bedrock".to_string(), "claude".to_string(), "fast".to_string()],
            },
            RemoteModelInfo {
                id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
                source: SourceKind::AwsBedrock,
                files: vec![],
                downloads: None,
                tags: vec!["bedrock".to_string(), "claude".to_string(), "reasoning".to_string()],
            },
            RemoteModelInfo {
                id: "amazon.nova-lite-v1:0".to_string(),
                source: SourceKind::AwsBedrock,
                files: vec![],
                downloads: None,
                tags: vec!["bedrock".to_string(), "nova".to_string()],
            },
        ];

        let needle = query.search.to_ascii_lowercase();
        let limit = if query.limit == 0 { 20 } else { query.limit };
        Ok(catalog
            .into_iter()
            .filter(|m| {
                needle.is_empty()
                    || m.id.to_ascii_lowercase().contains(&needle)
                    || m.tags.iter().any(|t| t.contains(&needle))
            })
            .take(limit)
            .collect())
    }
}
