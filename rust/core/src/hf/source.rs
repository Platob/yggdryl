//! Primary `BaseSource` backed by HuggingFace Hub with optimized local caching,
//! streaming SHA-256 hashing, and atomic disk commits.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, ETAG, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::cache::{BaseCache, CacheKey};
use crate::error::{Error, Result};
use crate::hf::HfConfig;
use crate::model::{ModelArtifact, ModelLocation, ModelSpec};
use crate::source::{
    BaseSource, DownloadProgress, ProgressCallback, RemoteModelInfo, ResolvedArtifact, SourceKind,
    SourceQuery,
};
use crate::uri::URL;

#[derive(Debug, Deserialize)]
struct HfApiModel {
    id: String,
    #[serde(default)]
    downloads: Option<u64>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    siblings: Vec<HfSibling>,
}

#[derive(Debug, Deserialize)]
struct HfSibling {
    rfilename: String,
}

/// HuggingFace Hub source tightly integrated with `BaseCache` for zero-retransfer caching.
pub struct HfSource {
    config: HfConfig,
    cache: Arc<dyn BaseCache>,
    client: reqwest::Client,
}

impl HfSource {
    /// Constructs a new `HfSource` backed by `cache`.
    pub fn new(config: HfConfig, cache: Arc<dyn BaseCache>) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("yggdryl/0.1.0"));
        if let Some(token) = &config.token {
            let value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|e| Error::Config(format!("invalid HF token header: {e}")))?;
            headers.insert(AUTHORIZATION, value);
        }

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(config.request_timeout_secs.max(5)))
            .build()?;

        Ok(Self {
            config,
            cache,
            client,
        })
    }

    /// Builds the HuggingFace Hub file resolve `URL`.
    pub fn resolve_url(&self, repo_id: &str, revision: &str, filename: &str) -> Result<URL> {
        URL::hf_resolve(&self.config.endpoint, repo_id, revision, filename)
    }

    /// Fetches a single file from HuggingFace Hub, returning immediately on local cache hit.
    pub async fn fetch_file(
        &self,
        repo_id: &str,
        revision: &str,
        filename: &str,
        progress: Option<ProgressCallback>,
    ) -> Result<ResolvedArtifact> {
        let key: CacheKey = URL::hf_locator(repo_id, revision, filename)?.into();

        if let Some(entry) = self.cache.get(&key)? {
            return Ok(ResolvedArtifact {
                local_path: entry.local_path,
                sha256: entry.sha256,
                size_bytes: entry.size_bytes,
                from_cache: true,
            });
        }

        let url = self.resolve_url(repo_id, revision, filename)?.to_string();
        let response = self.client.get(&url).send().await.map_err(|e| Error::Source {
            source_name: "hf".to_string(),
            message: format!("failed to request {url}: {e}"),
        })?;

        if !response.status().is_success() {
            return Err(Error::Source {
                source_name: "hf".to_string(),
                message: format!("HTTP {} fetching {url}", response.status()),
            });
        }

        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string());
        let total_bytes = response.content_length();

        let target_path = self.cache.target_path(&key);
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
                        source_name: "hf".to_string(),
                        message: format!("stream error downloading {filename}: {err}"),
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
            .commit_file(&key, &temp_path, sha256, downloaded, etag)?;

        Ok(ResolvedArtifact {
            local_path: entry.local_path,
            sha256: entry.sha256,
            size_bytes: entry.size_bytes,
            from_cache: false,
        })
    }
}

#[async_trait]
impl BaseSource for HfSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Hf
    }

    fn name(&self) -> &str {
        "hf"
    }

    fn supports(&self, spec: &ModelSpec) -> bool {
        matches!(spec.location, ModelLocation::Hf { .. })
    }

    async fn resolve(
        &self,
        spec: &ModelSpec,
        progress: Option<ProgressCallback>,
    ) -> Result<ModelArtifact> {
        let ModelLocation::Hf {
            repo_id,
            filename,
            revision,
            tokenizer_repo_id,
            tokenizer_filename,
        } = &spec.location
        else {
            return Err(Error::Source {
                source_name: "hf".to_string(),
                message: format!("model '{}' is not a HuggingFace location", spec.id),
            });
        };

        let weights = self
            .fetch_file(repo_id, revision, filename, progress)
            .await?;

        let tok_repo = tokenizer_repo_id.as_deref().unwrap_or(repo_id.as_str());
        let tok_file = tokenizer_filename.as_deref().unwrap_or("tokenizer.json");
        let tokenizer = self.fetch_file(tok_repo, revision, tok_file, None).await?;

        Ok(ModelArtifact {
            spec: spec.clone(),
            weights_path: Some(weights.local_path),
            tokenizer_path: Some(tokenizer.local_path),
            from_cache: weights.from_cache && tokenizer.from_cache,
        })
    }

    async fn search(&self, query: &SourceQuery) -> Result<Vec<RemoteModelInfo>> {
        let url = URL::hf_search(
            &self.config.endpoint,
            &query.search,
            query.limit,
            query.tag.as_deref(),
        )?
        .to_string();

        let resp = self.client.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(Error::Source {
                source_name: "hf".to_string(),
                message: format!("HTTP {} searching models", resp.status()),
            });
        }

        let models: Vec<HfApiModel> = resp.json().await?;
        Ok(models
            .into_iter()
            .map(|m| RemoteModelInfo {
                id: m.id,
                source: SourceKind::Hf,
                files: m.siblings.into_iter().map(|s| s.rfilename).collect(),
                downloads: m.downloads,
                tags: m.tags,
            })
            .collect())
    }
}
