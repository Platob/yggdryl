//! `IcebergUri` (`iceberg://...`) implementing `BaseURI` and `BaseURL` for seamless
//! protocol-level addressing of local Disk, RAM, AWS S3, and remote REST Apache Iceberg v3 tables.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::aws::Arl;
use crate::error::{Error, Result};
use crate::iceberg::spec::MAIN_BRANCH;
use crate::iceberg::table::{IcebergConfig, IcebergScanRequest, IcebergTable, normalize_branch_name};
use crate::memory::variant::{
    arrow_batches_to_byte_stream, byte_stream_to_arrow_batches, decode_mapped_arrow_batches,
    encode_batches_arrow_file,
};
use crate::memory::yggdryl_home_cache_root;
use crate::uri::{
    Authority, BaseURI, BaseURL, ByteStream, HttpUri, Lrl, MappedBytes, Mrl, RawUri, RfcUrn,
    Scheme, StreamBatchConfig, URI, URL, URN, normalize_slash_path, stream_from_bytes,
};

/// Returns the default local Iceberg v3 warehouse directory (`$HOME/.cache/yggdryl/iceberg`).
pub fn yggdryl_iceberg_dir() -> PathBuf {
    yggdryl_home_cache_root().join("iceberg")
}

/// First-class `iceberg://` resource locator implementing `BaseURI` and `BaseURL`.
///
/// Examples:
/// - `iceberg://local/ai/context_memory` -> local disk `$HOME/.cache/yggdryl/iceberg/ai/context_memory`
/// - `iceberg://local/agents/coder/memory@feature-branch?as_of_us=1798790000000000`
/// - `iceberg://mem/ephemeral/events@main` -> zero-copy RAM `mem://iceberg_ephemeral/events`
/// - `iceberg://s3/my-bucket/warehouse/ai/memory@main` -> AWS S3 `s3://my-bucket/warehouse/ai/memory`
/// - `iceberg://rest/catalog.internal:8181/ai/memory` -> remote Iceberg REST Catalog endpoint
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IcebergUri {
    inner: RawUri,
}

impl IcebergUri {
    /// Parses any `iceberg://` or `ice://` locator string into a normalized `IcebergUri`.
    pub fn parse(raw: &str) -> Result<Self> {
        let mut parsed = RawUri::parse(raw.trim())?;
        let kind = Scheme::parse(&parsed.scheme)?;
        if kind != Scheme::Iceberg {
            return Err(Error::Config(format!(
                "expected iceberg:// scheme, got '{}' in '{raw}'",
                parsed.scheme
            )));
        }
        parsed.scheme = "iceberg".to_string();
        if parsed.authority.is_none() {
            parsed.authority = Some(Authority::new("local", None));
        }

        // Extract optional `@branch_or_snapshot` suffix on final path segment into `?branch=...` or `?snapshot=...`
        let norm_path = normalize_slash_path(&parsed.path, true, false, false, true);
        let (clean_path, inline_ref) = split_inline_at_ref(&norm_path);
        if clean_path == "/" || clean_path.is_empty() {
            return Err(Error::Config(format!(
                "IcebergUri requires at least a table path segment: '{raw}'"
            )));
        }
        parsed.path = clean_path;

        if let Some(r) = inline_ref {
            if !r.is_empty() {
                if r.chars().all(|c| c.is_ascii_digit()) {
                    upsert_query_pair(&mut parsed.query, "snapshot", &r);
                } else {
                    upsert_query_pair(&mut parsed.query, "branch", &normalize_branch_name(&r));
                }
            }
        }
        Ok(Self { inner: parsed })
    }

    /// Builds a local-warehouse `IcebergUri` (`iceberg://local/<namespace>/<table>`).
    pub fn local(namespace: &str, table: &str) -> Result<Self> {
        let ns = namespace.trim_matches('/');
        let tbl = table.trim_matches('/');
        let path = if ns.is_empty() {
            format!("/{tbl}")
        } else {
            format!("/{ns}/{tbl}")
        };
        Self::parse(&format!("iceberg://local{path}"))
    }

    /// Builds an in-memory RAM `IcebergUri` (`iceberg://mem/<namespace>/<table>`).
    pub fn mem(namespace: &str, table: &str) -> Result<Self> {
        let ns = namespace.trim_matches('/');
        let tbl = table.trim_matches('/');
        let path = if ns.is_empty() {
            format!("/{tbl}")
        } else {
            format!("/{ns}/{tbl}")
        };
        Self::parse(&format!("iceberg://mem{path}"))
    }

    /// Builds an AWS S3-backed `IcebergUri` (`iceberg://s3/<bucket>/<prefix>/<table>`).
    pub fn s3(bucket: &str, prefix_and_table: &str) -> Result<Self> {
        let b = bucket.trim_matches('/');
        let p = prefix_and_table.trim_matches('/');
        Self::parse(&format!("iceberg://s3/{b}/{p}"))
    }

    /// Wraps any concrete physical `URL` (`Lrl`, `Mrl`, `Arl`) into an `IcebergUri` with `?warehouse=...`.
    pub fn from_table_url(table_url: &URL, branch: Option<&str>) -> Result<Self> {
        let name = table_url
            .file_name()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "table".to_string());
        let parent_str = match table_url.parent_uri()? {
            Some(p) => p.to_string(),
            None => table_url.to_string(),
        };
        let mut uri = Self::local("custom", &name)?;
        uri.set_query_param("location", &table_url.to_string())?;
        uri.set_query_param("warehouse", &parent_str)?;
        if let Some(b) = branch {
            uri.set_branch(b)?;
        }
        Ok(uri)
    }

    /// Warehouse backend selector (`"local"`, `"mem"`, `"s3"`, `"rest"`, or custom host).
    pub fn backend(&self) -> &str {
        self.inner
            .authority
            .as_ref()
            .map(|a| a.host.as_str())
            .filter(|h| !h.is_empty())
            .unwrap_or("local")
    }

    /// Logical namespace segments preceding the table name.
    pub fn namespace_parts(&self) -> Vec<String> {
        let mut parts = self.path_parts();
        if !parts.is_empty() {
            parts.pop();
        }
        parts
    }

    /// Table name (final path segment).
    pub fn table_name(&self) -> String {
        self.file_name().unwrap_or_else(|| "table".to_string())
    }

    /// Active branch name (`?branch=...`, defaulting to `"main"`).
    pub fn branch(&self) -> String {
        self.query_param("branch")
            .map(normalize_branch_name)
            .unwrap_or_else(|| MAIN_BRANCH.to_string())
    }

    /// Updates the target branch on this `IcebergUri` in place.
    pub fn set_branch(&mut self, branch: &str) -> Result<()> {
        self.set_query_param("branch", &normalize_branch_name(branch))
    }

    /// Fluent builder selecting a specific Iceberg branch.
    pub fn with_branch(mut self, branch: &str) -> Result<Self> {
        self.set_branch(branch)?;
        Ok(self)
    }

    /// Optional explicit snapshot ID (`?snapshot=<i64>`) for time-travel reads.
    pub fn snapshot_id(&self) -> Option<i64> {
        self.query_param("snapshot")
            .and_then(|s| s.parse::<i64>().ok())
    }

    /// Fluent builder pinning a specific Iceberg `snapshot_id`.
    pub fn with_snapshot_id(mut self, snapshot_id: i64) -> Result<Self> {
        self.set_query_param("snapshot", &snapshot_id.to_string())?;
        Ok(self)
    }

    /// Optional 64-bit nanosecond timestamp (`?as_of_ns=<i64>`, or legacy `?as_of_us=`) for point-in-time reads.
    pub fn as_of_timestamp_ns(&self) -> Option<i64> {
        if let Some(ns) = self.query_param("as_of_ns").and_then(|s| s.parse::<i64>().ok()) {
            return Some(ns);
        }
        self.query_param("as_of_us")
            .and_then(|s| s.parse::<i64>().ok())
            .map(crate::iceberg::normalize_to_nanos)
    }

    /// Fluent builder attaching `?as_of_ns=<timestamp_ns>`.
    pub fn with_as_of_ns(mut self, timestamp_ns: i64) -> Result<Self> {
        self.set_query_param("as_of_ns", &timestamp_ns.to_string())?;
        Ok(self)
    }

    /// Resolves this `IcebergUri` into its underlying physical table root `URL`
    /// (`URL::Lrl`, `URL::Mrl`, `URL::Arl`, or `URL::Http`).
    pub fn resolve_storage_url(&self) -> Result<URL> {
        if let Some(explicit_loc) = self.query_param("location") {
            return URL::parse(explicit_loc);
        }
        if let Some(wh) = self.query_param("warehouse") {
            let base = URL::parse(wh)?;
            let rel = self.inner.path.trim_start_matches('/');
            return base.join(rel);
        }

        let parts = self.path_parts();
        match self.backend().to_ascii_lowercase().as_str() {
            "" | "local" | "file" | "fs" => {
                let mut p = yggdryl_iceberg_dir();
                for seg in &parts {
                    p.push(seg);
                }
                Ok(URL::Lrl(Lrl::from_path(&p)))
            }
            "mem" | "ram" | "memory" => {
                let (ns, rest) = match parts.as_slice() {
                    [] => ("iceberg".to_string(), "table".to_string()),
                    [only] => ("iceberg".to_string(), only.clone()),
                    [first, tail @ ..] => (format!("iceberg_{first}"), tail.join("/")),
                };
                Ok(URL::Mrl(Mrl::new(&ns, &rest)?))
            }
            "s3" | "s3a" | "s3n" | "aws" => {
                if parts.len() < 2 {
                    return Err(Error::Config(format!(
                        "S3 IcebergUri requires 'iceberg://s3/<bucket>/<table>', got '{self}'"
                    )));
                }
                let bucket = &parts[0];
                let key = parts[1..].join("/");
                Ok(URL::Arl(Arl::s3(bucket, &key)))
            }
            "rest" => {
                if parts.len() < 2 {
                    return Err(Error::Config(format!(
                        "REST IcebergUri requires 'iceberg://rest/<host>/<ns>/<table>', got '{self}'"
                    )));
                }
                let host = &parts[0];
                let use_tls = self
                    .query_param("tls")
                    .map(|v| v != "false" && v != "0")
                    .unwrap_or(true);
                let base = if use_tls {
                    HttpUri::https(host)?
                } else {
                    HttpUri::http(host)?
                };
                let (ns, tbl) = if parts.len() == 2 {
                    ("default".to_string(), parts[1].clone())
                } else {
                    (
                        parts[1..parts.len() - 1].join("%1F"),
                        parts.last().cloned().unwrap_or_default(),
                    )
                };
                let endpoint = base.join(&format!("v1/namespaces/{ns}/tables/{tbl}"))?;
                Ok(URL::Http(endpoint))
            }
            custom_host => {
                // Treat custom host as remote HTTPS Iceberg REST catalog host or local path
                let port_suffix = self
                    .port()
                    .map(|p| format!(":{p}"))
                    .unwrap_or_default();
                let base = HttpUri::https(format!("{custom_host}{port_suffix}"))?;
                let rel = self.inner.path.trim_start_matches('/');
                Ok(URL::Http(base.join(&format!("v1/tables/{rel}"))?))
            }
        }
    }

    /// Opens or creates the `IcebergTable` addressed by this `IcebergUri` with `schema` and `config`.
    pub async fn open_table(
        &self,
        schema: Arc<Schema>,
        config: IcebergConfig,
    ) -> Result<IcebergTable> {
        let storage_url = self.resolve_storage_url()?;
        IcebergTable::open_or_create(storage_url, schema, config).await
    }
}

fn default_generic_iceberg_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new(
            "created_at_ns",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
        Field::new("payload", DataType::Binary, true),
    ]))
}

fn split_inline_at_ref(path: &str) -> (String, Option<String>) {
    if let Some(slash_pos) = path.rfind('/') {
        let last_seg = &path[slash_pos + 1..];
        if let Some((tbl, ref_part)) = last_seg.split_once('@') {
            if !tbl.is_empty() {
                let prefix = &path[..=slash_pos];
                return (format!("{prefix}{tbl}"), Some(ref_part.to_string()));
            }
        }
    }
    (path.to_string(), None)
}

fn upsert_query_pair(query: &mut Vec<(String, String)>, key: &str, val: &str) {
    if !query.iter().any(|(k, _)| k == key) {
        query.push((key.to_string(), val.to_string()));
    }
}

#[async_trait]
impl BaseURI for IcebergUri {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Iceberg
    }

    fn scheme(&self) -> &str {
        "iceberg"
    }

    fn authority(&self) -> Option<&Authority> {
        self.inner.authority.as_ref()
    }

    fn path(&self) -> &str {
        &self.inner.path
    }

    fn query(&self) -> &[(String, String)] {
        &self.inner.query
    }

    fn fragment(&self) -> Option<&str> {
        self.inner.fragment.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        if scheme != Scheme::Iceberg {
            return Err(Error::Config(format!(
                "IcebergUri only supports scheme 'iceberg', not '{}'",
                scheme.as_str()
            )));
        }
        self.inner.scheme = "iceberg".to_string();
        Ok(())
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        self.inner.authority = Some(authority.unwrap_or_else(|| Authority::new("local", None)));
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let norm = normalize_slash_path(path, true, false, false, true);
        let (clean, inline_ref) = split_inline_at_ref(&norm);
        self.inner.path = clean;
        if let Some(r) = inline_ref {
            let _ = self.set_branch(&r);
        }
        Ok(())
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        self.inner.query = query;
        Ok(())
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        self.inner.fragment = fragment.map(ToString::to_string);
        Ok(())
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Url(URL::Iceberg(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Iceberg(self.clone()))
    }

    fn to_urn(&self) -> Result<URN> {
        let ns = self.namespace_parts().join(":");
        let nss = if ns.is_empty() {
            format!("iceberg:{}:{}", self.backend(), self.table_name())
        } else {
            format!("iceberg:{}:{ns}:{}", self.backend(), self.table_name())
        };
        Ok(URN::Rfc(RfcUrn::new("yggdryl", nss)?))
    }

    async fn create(&self) -> Result<bool> {
        let root = self.resolve_storage_url()?;
        let hint = root.join("metadata/version-hint.text")?;
        if hint.exists().await.unwrap_or(false) {
            return Ok(false);
        }
        let table = IcebergTable::open_or_create(
            root,
            default_generic_iceberg_schema(),
            IcebergConfig::default(),
        )
        .await?;
        let _ = table.create_branch(&self.branch(), None).await?;
        Ok(true)
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        let root = self.resolve_storage_url()?;
        let table = IcebergTable::open_existing(root, IcebergConfig::default()).await?;
        let schema = table
            .metadata()
            .active_arrow_schema()
            .unwrap_or_else(|| Arc::clone(table.arrow_schema()));
        let req = IcebergScanRequest {
            branch: self.branch(),
            snapshot_id: self.snapshot_id(),
            as_of_timestamp_ns: self.as_of_timestamp_ns(),
            ..IcebergScanRequest::default()
        };
        let batches = table.scan_batches(req).await?;
        encode_batches_arrow_file(&schema, &batches, table.config().chunk_size_rows)
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        Ok(MappedBytes::Owned(Bytes::from(self.read_bytes().await?)))
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        let root = self.resolve_storage_url()?;
        let icfg = IcebergConfig {
            stream_batch: config.sanitized(),
            ..IcebergConfig::default()
        };
        let table = IcebergTable::open_existing(root, icfg).await?;
        let schema = table
            .metadata()
            .active_arrow_schema()
            .unwrap_or_else(|| Arc::clone(table.arrow_schema()));
        let chunk_rows = table.config().chunk_size_rows;
        let req = IcebergScanRequest {
            branch: self.branch(),
            snapshot_id: self.snapshot_id(),
            as_of_timestamp_ns: self.as_of_timestamp_ns(),
            ..IcebergScanRequest::default()
        };
        let batches_stream = table.scan_stream(req).await?;
        Ok(arrow_batches_to_byte_stream(schema, batches_stream, chunk_rows))
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let stream = stream_from_bytes(data.to_vec(), &StreamBatchConfig::default());
        let _ = self
            .write_stream(stream, &StreamBatchConfig::default())
            .await?;
        Ok(())
    }

    async fn write_stream(&self, mut stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        use futures_util::{StreamExt, stream as fstream};
        use std::sync::atomic::{AtomicU64, Ordering};

        let cfg = config.sanitized();
        let Some(first_res) = stream.next().await else {
            return Ok(0);
        };
        let first = first_res?;
        if first.is_empty() {
            return Ok(0);
        }

        // Random-access Arrow IPC File (`ARROW1` magic) requires footer at end of stream:
        if first.len() >= 6 && &first[..6] == b"ARROW1" {
            let mut all = first.to_vec();
            while let Some(chunk_res) = stream.next().await {
                let c = chunk_res?;
                if let Some(limit) = cfg.max_memory_bytes {
                    if all.len().saturating_add(c.len()) > limit {
                        return Err(Error::InsufficientResources(format!(
                            "Arrow IPC File write exceeded max_memory_bytes ({limit})"
                        )));
                    }
                }
                all.extend_from_slice(&c);
            }
            let total_len = all.len() as u64;
            let mapped = MappedBytes::Owned(Bytes::from(all));
            let batches = decode_mapped_arrow_batches(&mapped, None)?;
            let schema = batches
                .first()
                .map(RecordBatch::schema)
                .unwrap_or_else(default_generic_iceberg_schema);
            let icfg = IcebergConfig {
                stream_batch: cfg,
                ..IcebergConfig::default()
            };
            let table = IcebergTable::open_or_create(self.resolve_storage_url()?, schema, icfg).await?;
            let branch = self.branch();
            for b in batches {
                let _ = table.append_batch(&branch, b).await?;
            }
            let _ = table.flush_branch(&branch).await?;
            return Ok(total_len);
        }

        // True zero-buffering streaming path for Apache Arrow IPC Stream!
        let byte_counter = Arc::new(AtomicU64::new(first.len() as u64));
        let counter_clone = Arc::clone(&byte_counter);
        let counted_tail = stream.map(move |res| {
            if let Ok(ref b) = res {
                counter_clone.fetch_add(b.len() as u64, Ordering::Relaxed);
            }
            res
        });
        let full_byte_stream: ByteStream =
            Box::pin(fstream::once(async move { Ok(first) }).chain(counted_tail));
        let mut batch_stream = byte_stream_to_arrow_batches(full_byte_stream);

        let Some(first_batch_res) = batch_stream.next().await else {
            return Ok(byte_counter.load(Ordering::Relaxed));
        };
        let first_batch = first_batch_res?;
        let schema = first_batch.schema();

        let icfg = IcebergConfig {
            stream_batch: cfg,
            ..IcebergConfig::default()
        };
        let table = IcebergTable::open_or_create(self.resolve_storage_url()?, schema, icfg).await?;
        let branch = self.branch();
        let chained_batches =
            Box::pin(fstream::once(async move { Ok(first_batch) }).chain(batch_stream));
        let _ = table.append_stream(&branch, chained_batches).await?;
        Ok(byte_counter.load(Ordering::Relaxed))
    }

    async fn exists(&self) -> Result<bool> {
        let root = self.resolve_storage_url()?;
        let hint = root.join("metadata/version-hint.text")?;
        hint.exists().await
    }

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        let root = self.resolve_storage_url()?;
        root.ls(recursive).await
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        let root = self.resolve_storage_url()?;
        root.glob(pattern).await
    }

    async fn delete(&self) -> Result<bool> {
        let root = self.resolve_storage_url()?;
        root.delete().await
    }
}

#[async_trait]
impl BaseURL for IcebergUri {}

impl fmt::Display for IcebergUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl FromStr for IcebergUri {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for IcebergUri {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for IcebergUri {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        IcebergUri::parse(&s).map_err(serde::de::Error::custom)
    }
}
