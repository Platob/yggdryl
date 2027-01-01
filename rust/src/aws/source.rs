//! AWS `BaseSource` supporting S3 local-cached artifacts plus Bedrock/SageMaker descriptors.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures_util::StreamExt;
use reqwest::header::{ETAG, HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::aws::{Arl, AwsConfig, AwsSigV4};
use crate::cache::{BaseCache, CacheKey};
use crate::error::{Error, Result};
use crate::model::{ModelArtifact, ModelLocation, ModelSpec};
use crate::source::{
    BaseSource, DownloadProgress, ProgressCallback, RemoteModelInfo, ResolvedArtifact, SourceKind,
    SourceQuery,
};

/// AWS cloud model source (S3 artifact sync + Bedrock / SageMaker metadata resolution).
pub struct AwsSource {
    config: AwsConfig,
    cache: Arc<dyn BaseCache>,
    client: reqwest::Client,
}

impl AwsSource {
    /// Creates a new `AwsSource`.
    pub fn new(config: AwsConfig, cache: Arc<dyn BaseCache>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            config,
            cache,
            client,
        })
    }

    /// Computes the specialized AWS Resource Locator (`Arl`) for an S3 object.
    pub fn s3_object_arl(&self, bucket: &str, key: &str) -> Result<Arl> {
        Arl::s3_http(
            bucket,
            key,
            &self.config.region,
            self.config.endpoint_override.as_deref(),
        )
    }

    /// Fetches an S3 object into the local `BaseCache` with zero-retransfer cache hits.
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
        let mut req = self.client.get(arl.to_string());

        if let Some(signer) = AwsSigV4::from_config(&self.config) {
            let signed = signer.sign_uri("s3", "GET", &arl, &[], Utc::now(), &[])?;
            let mut hmap = HeaderMap::new();
            for (k, v) in signed {
                if k == "host" {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&v),
                ) {
                    hmap.insert(hn, hv);
                }
            }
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
        if let Some(parent) = target_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let temp_path = target_path.with_extension(format!("part.{}", uuid::Uuid::new_v4()));

        let mut file = tokio::fs::File::create(&temp_path).await?;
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
                if !self.config.is_ready() {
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
