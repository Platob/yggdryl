//! Polymorphic Apache Iceberg v3 Catalog abstraction (`BaseIcebergCatalog`),
//! unified `StorageIcebergCatalog` (Local Disk `Lrl`, RAM `Mrl`, AWS S3 `Arl`),
//! and remote `RestIcebergCatalog` (Apache Iceberg REST Catalog v1 with Bearer or `AwsSigV4` auth).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use arrow_schema::Schema;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::aws::AwsConfig;
use crate::error::{Error, Result};
use crate::iceberg::table::{IcebergConfig, IcebergTable};
use crate::iceberg::uri::{IcebergUri, yggdryl_iceberg_dir};
#[cfg(not(target_arch = "wasm32"))]
use crate::uri::HttpUri;
use crate::uri::{BaseURI, Lrl, URL};

/// Core abstract `BaseIcebergCatalog` trait unifying local filesystem/RAM warehouses,
/// direct S3 object-storage warehouses, and remote Apache Iceberg REST v1 catalogs.
#[async_trait]
pub trait BaseIcebergCatalog: Send + Sync {
    /// Catalog identifier (e.g. `"local"`, `"mem"`, `"s3"`, `"rest"`).
    fn name(&self) -> &str;

    /// Base warehouse or catalog endpoint `URL`.
    fn warehouse_url(&self) -> &URL;

    /// Returns `true` when backed by a remote cloud/REST endpoint.
    fn is_remote(&self) -> bool;

    /// Resolves the physical storage `URL` for `<namespace>/<table>`.
    fn table_url(&self, namespace: &[&str], table: &str) -> Result<URL>;

    /// Builds a canonical `IcebergUri` (`iceberg://...`) for `<namespace>/<table>`.
    fn table_uri(
        &self,
        namespace: &[&str],
        table: &str,
        branch: Option<&str>,
    ) -> Result<IcebergUri> {
        let loc = self.table_url(namespace, table)?;
        IcebergUri::from_table_url(&loc, branch)
    }

    /// Checks whether `<namespace>/<table>` already exists in the catalog.
    async fn table_exists(&self, namespace: &[&str], table: &str) -> Result<bool>;

    /// Loads or creates an `IcebergTable` (`format-version: 3`), sharing in-process handles
    /// so concurrent writers coordinate through the same realtime MemTable & OCC lock.
    async fn load_or_create_table(
        &self,
        namespace: &[&str],
        table: &str,
        schema: Arc<Schema>,
        config: IcebergConfig,
    ) -> Result<Arc<IcebergTable>>;

    /// Drops `<namespace>/<table>` and removes its underlying data/metadata (best-effort idempotent).
    async fn drop_table(&self, namespace: &[&str], table: &str) -> Result<bool>;

    /// Lists table names registered under `namespace`.
    async fn list_tables(&self, namespace: &[&str]) -> Result<Vec<String>>;
}

/// Unified storage-backed Iceberg v3 catalog working transparently over Local Disk (`URL::Lrl`),
/// zero-copy RAM (`URL::Mrl`), or AWS S3 (`URL::Arl`).
pub struct StorageIcebergCatalog {
    name: String,
    warehouse: URL,
    tables: RwLock<HashMap<String, Arc<IcebergTable>>>,
}

impl StorageIcebergCatalog {
    /// Creates a `StorageIcebergCatalog` rooted at any `warehouse` `URL` (`file://`, `mem://`, `s3://`).
    pub fn new(name: impl Into<String>, warehouse: URL) -> Self {
        Self {
            name: name.into(),
            warehouse,
            tables: RwLock::new(HashMap::new()),
        }
    }

    /// Opens the default local Iceberg v3 catalog at `$HOME/.cache/yggdryl/iceberg`.
    pub fn open_default_local() -> Result<Self> {
        let dir = yggdryl_iceberg_dir();
        std::fs::create_dir_all(&dir)?;
        Ok(Self::new("local", URL::Lrl(Lrl::from_path(&dir))))
    }

    /// Synchronously loads or creates an `IcebergTable` (used during synchronous `Runtime::build`).
    pub fn load_or_create_table_sync(
        &self,
        namespace: &[&str],
        table: &str,
        schema: Arc<Schema>,
        config: IcebergConfig,
    ) -> Result<Arc<IcebergTable>> {
        let turl = self.table_url(namespace, table)?;
        let key = turl.canonical_string();
        if let Ok(guard) = self.tables.read() {
            if let Some(existing) = guard.get(&key) {
                return Ok(Arc::clone(existing));
            }
        }
        let opened = Arc::new(IcebergTable::open_or_create_sync(turl, schema, config)?);
        if let Ok(mut guard) = self.tables.write() {
            let entry = guard
                .entry(key)
                .or_insert_with(|| Arc::clone(&opened));
            return Ok(Arc::clone(entry));
        }
        Ok(opened)
    }
}

#[async_trait]
impl BaseIcebergCatalog for StorageIcebergCatalog {
    fn name(&self) -> &str {
        &self.name
    }

    fn warehouse_url(&self) -> &URL {
        &self.warehouse
    }

    fn is_remote(&self) -> bool {
        matches!(self.warehouse, URL::Arl(_) | URL::Http(_))
    }

    fn table_url(&self, namespace: &[&str], table: &str) -> Result<URL> {
        let mut url = self.warehouse.clone();
        for ns in namespace {
            let clean = ns.trim_matches('/');
            if !clean.is_empty() {
                url = url.join(clean)?;
            }
        }
        let clean_tbl = table.trim_matches('/');
        if clean_tbl.is_empty() {
            return Err(Error::Config("Iceberg table name cannot be empty".to_string()));
        }
        url.join(clean_tbl)
    }

    async fn table_exists(&self, namespace: &[&str], table: &str) -> Result<bool> {
        let turl = self.table_url(namespace, table)?;
        turl.join("metadata/version-hint.text")?.exists().await
    }

    async fn load_or_create_table(
        &self,
        namespace: &[&str],
        table: &str,
        schema: Arc<Schema>,
        config: IcebergConfig,
    ) -> Result<Arc<IcebergTable>> {
        let turl = self.table_url(namespace, table)?;
        let key = turl.canonical_string();
        if let Ok(guard) = self.tables.read() {
            if let Some(existing) = guard.get(&key) {
                return Ok(Arc::clone(existing));
            }
        }
        let opened = Arc::new(IcebergTable::open_or_create(turl, schema, config).await?);
        if let Ok(mut guard) = self.tables.write() {
            let entry = guard
                .entry(key)
                .or_insert_with(|| Arc::clone(&opened));
            return Ok(Arc::clone(entry));
        }
        Ok(opened)
    }

    async fn drop_table(&self, namespace: &[&str], table: &str) -> Result<bool> {
        let turl = self.table_url(namespace, table)?;
        let key = turl.canonical_string();
        if let Ok(mut guard) = self.tables.write() {
            guard.remove(&key);
        }
        turl.delete().await
    }

    async fn list_tables(&self, namespace: &[&str]) -> Result<Vec<String>> {
        let mut ns_url = self.warehouse.clone();
        for ns in namespace {
            let clean = ns.trim_matches('/');
            if !clean.is_empty() {
                ns_url = ns_url.join(clean)?;
            }
        }
        let mut found = Vec::new();
        if let Some(lrl) = ns_url.as_lrl() {
            if let Ok(path) = lrl.to_path() {
                if let Ok(entries) = std::fs::read_dir(path) {
                    for ent in entries.flatten() {
                        let p = ent.path();
                        if p.is_dir() && p.join("metadata").join("version-hint.text").exists() {
                            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                                found.push(name.to_string());
                            }
                        }
                    }
                }
            }
        }
        if let Ok(guard) = self.tables.read() {
            let prefix = format!("{}/", ns_url.canonical_string().trim_end_matches('/'));
            for k in guard.keys() {
                if let Some(rest) = k.strip_prefix(&prefix) {
                    if !rest.contains('/') && !found.iter().any(|x| x == rest) {
                        found.push(rest.to_string());
                    }
                }
            }
        }
        found.sort();
        Ok(found)
    }
}

/// Remote Apache Iceberg REST Catalog v1 configuration (`https://.../v1/...`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestCatalogConfig {
    /// Base REST catalog endpoint (e.g. `https://s3tables.us-east-1.amazonaws.com/iceberg` or `https://polaris.internal`).
    pub endpoint: String,
    /// Remote warehouse root `URL` (e.g. `s3://my-iceberg-warehouse` or local fallback).
    pub warehouse_location: String,
    /// Optional OAuth2 / Bearer token.
    pub bearer_token: Option<String>,
    /// Optional AWS credentials for SigV4-authenticated Iceberg REST Catalogs (AWS S3 Tables / Glue).
    pub aws: Option<AwsConfig>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Deserialize)]
struct RestLoadTableResponse {
    #[serde(rename = "metadata-location")]
    #[allow(dead_code)]
    metadata_location: Option<String>,
    metadata: Option<crate::iceberg::spec::IcebergTableMetadata>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Deserialize)]
struct RestListTablesResponse {
    #[serde(default)]
    identifiers: Vec<RestTableIdentifier>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Deserialize)]
struct RestTableIdentifier {
    name: String,
}

/// Remote Apache Iceberg REST Catalog v1 client adapter reusing `HttpUri` and centralized
/// TTL-cached `AwsContext` SigV4 signing.
#[cfg(not(target_arch = "wasm32"))]
pub struct RestIcebergCatalog {
    name: String,
    endpoint_url: URL,
    warehouse_url: URL,
    bearer_token: Option<String>,
    aws_ctx: Option<Arc<crate::aws::AwsContext>>,
    client: reqwest::Client,
    tables: RwLock<HashMap<String, Arc<IcebergTable>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RestIcebergCatalog {
    /// Creates a new `RestIcebergCatalog` from `RestCatalogConfig`.
    pub fn new(name: impl Into<String>, cfg: RestCatalogConfig) -> Result<Self> {
        let http = HttpUri::parse(&cfg.endpoint)?;
        let endpoint_url = URL::Http(http);
        let warehouse_url = URL::parse(&cfg.warehouse_location)?;
        let client = reqwest::Client::builder()
            .user_agent(concat!("yggdryl-iceberg/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let aws_ctx = match cfg.aws {
            Some(aws_cfg) => Some(Arc::new(crate::aws::AwsContext::new(aws_cfg)?)),
            None => None,
        };
        Ok(Self {
            name: name.into(),
            endpoint_url,
            warehouse_url,
            bearer_token: cfg.bearer_token,
            aws_ctx,
            client,
            tables: RwLock::new(HashMap::new()),
        })
    }

    /// Creates a new `RestIcebergCatalog` sharing an existing centralized `Arc<AwsContext>`.
    pub fn with_aws_context(
        name: impl Into<String>,
        endpoint: &str,
        warehouse_location: &str,
        aws_ctx: Arc<crate::aws::AwsContext>,
    ) -> Result<Self> {
        let endpoint_url = URL::Http(HttpUri::parse(endpoint)?);
        let warehouse_url = URL::parse(warehouse_location)?;
        let client = reqwest::Client::builder()
            .user_agent(concat!("yggdryl-iceberg/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            name: name.into(),
            endpoint_url,
            warehouse_url,
            bearer_token: None,
            aws_ctx: Some(aws_ctx),
            client,
            tables: RwLock::new(HashMap::new()),
        })
    }

    fn namespace_segment(namespace: &[&str]) -> String {
        if namespace.is_empty() {
            "default".to_string()
        } else {
            namespace.join("%1F")
        }
    }

    async fn send_rest(
        &self,
        method: reqwest::Method,
        rel_path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response> {
        let target = self.endpoint_url.join(rel_path)?;
        let payload = body.unwrap_or_default();
        let mut req = self.client.request(method.clone(), target.to_string());

        if let Some(token) = &self.bearer_token {
            req = req.bearer_auth(token);
        } else if let Some(aws) = &self.aws_ctx {
            if let Some(signed_headers) = aws
                .sign_uri_headers(
                    &crate::aws::AwsService::S3Tables,
                    method.as_str(),
                    &target,
                    None,
                    &payload,
                    &[],
                )
                .await?
            {
                req = req.headers(signed_headers);
            }
        }

        if !payload.is_empty() {
            req = req
                .header("content-type", "application/json")
                .body(payload);
        }
        Ok(req.send().await?)
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl BaseIcebergCatalog for RestIcebergCatalog {
    fn name(&self) -> &str {
        &self.name
    }

    fn warehouse_url(&self) -> &URL {
        &self.warehouse_url
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn table_url(&self, namespace: &[&str], table: &str) -> Result<URL> {
        let mut u = self.warehouse_url.clone();
        for ns in namespace {
            let clean = ns.trim_matches('/');
            if !clean.is_empty() {
                u = u.join(clean)?;
            }
        }
        u.join(table.trim_matches('/'))
    }

    async fn table_exists(&self, namespace: &[&str], table: &str) -> Result<bool> {
        let ns = Self::namespace_segment(namespace);
        let path = format!("v1/namespaces/{ns}/tables/{}", table.trim());
        match self.send_rest(reqwest::Method::HEAD, &path, None).await {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => {
                // Fallback to checking warehouse storage directly
                let turl = self.table_url(namespace, table)?;
                turl.join("metadata/version-hint.text")?.exists().await
            }
        }
    }

    async fn load_or_create_table(
        &self,
        namespace: &[&str],
        table: &str,
        schema: Arc<Schema>,
        config: IcebergConfig,
    ) -> Result<Arc<IcebergTable>> {
        let ns = Self::namespace_segment(namespace);
        let path = format!("v1/namespaces/{ns}/tables/{}", table.trim());

        // Resolve remote table storage location from REST metadata when reachable, else warehouse_url
        let resolved_loc = match self.send_rest(reqwest::Method::GET, &path, None).await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(loaded) = resp.json::<RestLoadTableResponse>().await {
                    loaded
                        .metadata
                        .and_then(|m| URL::parse(&m.location).ok())
                        .unwrap_or(self.table_url(namespace, table)?)
                } else {
                    self.table_url(namespace, table)?
                }
            }
            _ => self.table_url(namespace, table)?,
        };

        let key = resolved_loc.canonical_string();
        if let Ok(guard) = self.tables.read() {
            if let Some(existing) = guard.get(&key) {
                return Ok(Arc::clone(existing));
            }
        }

        let opened = Arc::new(IcebergTable::open_or_create(resolved_loc, schema, config).await?);
        if let Ok(mut guard) = self.tables.write() {
            let entry = guard
                .entry(key)
                .or_insert_with(|| Arc::clone(&opened));
            return Ok(Arc::clone(entry));
        }
        Ok(opened)
    }

    async fn drop_table(&self, namespace: &[&str], table: &str) -> Result<bool> {
        let ns = Self::namespace_segment(namespace);
        let path = format!("v1/namespaces/{ns}/tables/{}?purgeRequested=true", table.trim());
        let _ = self.send_rest(reqwest::Method::DELETE, &path, None).await;
        let turl = self.table_url(namespace, table)?;
        if let Ok(mut guard) = self.tables.write() {
            guard.remove(&turl.canonical_string());
        }
        turl.delete().await
    }

    async fn list_tables(&self, namespace: &[&str]) -> Result<Vec<String>> {
        let ns = Self::namespace_segment(namespace);
        let path = format!("v1/namespaces/{ns}/tables");
        let resp = self.send_rest(reqwest::Method::GET, &path, None).await?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let body: RestListTablesResponse = resp.json().await?;
        let mut names: Vec<String> = body.identifiers.into_iter().map(|i| i.name).collect();
        names.sort();
        Ok(names)
    }
}
