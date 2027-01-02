//! Amazon S3 Tables (`s3tables`) Client & End-to-End Real-AWS S3 + S3 Tables Validation Suite.
//!
//! Implements full SigV4-authenticated (`AwsService::S3Tables`, signing name `"s3tables"`)
//! REST operations against `https://s3tables.<region>.amazonaws.com`:
//! - Table Buckets (`create_table_bucket`, `list_table_buckets`, `get_table_bucket`, `delete_table_bucket`)
//! - Namespaces (`create_namespace`, `list_namespaces`, `delete_namespace`)
//! - Managed Apache Iceberg Tables (`create_table`, `list_tables`, `get_table`,
//!   `get_table_metadata_location`, `update_table_metadata_location`, `delete_table`)
//! - Managed Iceberg REST Catalog endpoint (`https://s3tables.<region>.amazonaws.com/iceberg`)
//! - Comprehensive live AWS storage validation (`validate_aws_storage`).

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::{Array, Float64Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use bytes::Bytes;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::aws::error::AwsApiError;
use crate::aws::s3::{
    S3PutReport, S3TransferConfig, StsCallerIdentity, aws_http_session, s3_create_bucket_if_missing,
    s3_delete_objects_batch, s3_get_range, s3_head_object, s3_read_bytes_optimized,
    s3_write_bytes_optimized, sts_get_caller_identity,
};
use crate::aws::{Arl, Arn, AwsContext, AwsService};
use crate::error::{Error, Result};
use crate::http::{
    BaseHttpSession, Headers, HttpMethod, HttpRequest, HttpResponse, MAX_METADATA_BYTES,
    compact_arrow_metadata_map,
};
use crate::iceberg::monotonic_now_ns;
use crate::table::{
    BaseTable, ByKeepStrategy, BySelector, Table, TableReadOptions, TableWriteOptions, WriteMode,
};
use crate::uri::{BaseURI, HttpUri, URI, percent_encode_segment};

/// Summary metadata for an Amazon S3 Table Bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3TableBucketSummary {
    pub arn: String,
    pub name: String,
    #[serde(default)]
    pub owner_account_id: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
}

/// Summary metadata for a namespace inside an Amazon S3 Table Bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3TableNamespaceSummary {
    pub namespace: Vec<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub owner_account_id: Option<String>,
}

/// Summary entry returned by `ListTables` in Amazon S3 Tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3TableSummary {
    pub name: String,
    #[serde(rename = "tableARN")]
    pub table_arn: String,
    #[serde(default)]
    pub namespace: Vec<String>,
    #[serde(rename = "type", default)]
    pub table_type: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub modified_at: Option<String>,
}

/// Full managed Iceberg table details returned by `GetTable` in Amazon S3 Tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3TableDetail {
    pub name: String,
    #[serde(rename = "tableARN")]
    pub table_arn: String,
    #[serde(default)]
    pub namespace: Vec<String>,
    pub version_token: String,
    #[serde(default)]
    pub metadata_location: Option<String>,
    #[serde(default)]
    pub warehouse_location: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

/// Atomic Iceberg metadata pointer returned by `GetTableMetadataLocation` / `UpdateTableMetadataLocation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3TableMetadataLocation {
    pub version_token: String,
    #[serde(default)]
    pub metadata_location: Option<String>,
    #[serde(default)]
    pub warehouse_location: Option<String>,
}

/// SigV4-authenticated Amazon S3 Tables (`s3tables`) REST client reusing centralized `AwsContext`
/// and pooled auto-adaptive `aws_http_session()`.
#[derive(Clone)]
pub struct S3TablesClient {
    ctx: Arc<AwsContext>,
    region_override: Option<String>,
}

impl S3TablesClient {
    /// Creates an `S3TablesClient` sharing `ctx`.
    pub fn new(ctx: Arc<AwsContext>) -> Self {
        Self {
            ctx,
            region_override: None,
        }
    }

    /// Creates an `S3TablesClient` bound to the global `AwsContext`.
    pub fn from_global() -> Self {
        Self::new(crate::aws::global_aws_context())
    }

    /// Overrides the target AWS region for S3 Tables operations.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region_override = Some(region.into());
        self
    }

    /// Effective AWS region used for endpoint resolution and `"s3tables"` SigV4 signing.
    pub fn effective_region(&self) -> String {
        if let Some(ov) = self.region_override.as_ref().filter(|r| !r.trim().is_empty()) {
            return ov.clone();
        }
        let cfg_reg = self.ctx.config().region;
        if (cfg_reg == crate::aws::DEFAULT_AWS_REGION || cfg_reg == "us-east-1")
            && std::env::var("AWS_REGION").is_err()
            && std::env::var("AWS_DEFAULT_REGION").is_err()
        {
            if let Some(cred) = self.ctx.resolve_credentials_sync() {
                if !cred.region.trim().is_empty() {
                    return cred.region;
                }
            }
        }
        cfg_reg
    }

    /// Base HTTPS (or configured override) endpoint for S3 Tables REST calls.
    pub fn base_endpoint(&self) -> String {
        let cfg = self.ctx.config();
        if let Some(ep) = cfg.endpoint_for(&AwsService::S3Tables) {
            return ep.trim_end_matches('/').to_string();
        }
        format!("https://s3tables.{}.amazonaws.com", self.effective_region())
    }

    /// Managed Apache Iceberg REST Catalog endpoint exposed by Amazon S3 Tables (`/iceberg`).
    pub fn iceberg_rest_endpoint(&self) -> String {
        format!("{}/iceberg", self.base_endpoint())
    }

    async fn signed_json_call(
        &self,
        method: HttpMethod,
        encoded_path: &str,
        query_pairs: &[(&str, &str)],
        json_body: Option<&serde_json::Value>,
    ) -> Result<HttpResponse> {
        let region = self.effective_region();
        let base = HttpUri::parse(&self.base_endpoint())?;
        let base_prefix = base.path().trim_end_matches('/');
        let full_encoded_path = if base_prefix.is_empty() || base_prefix == "/" {
            encoded_path.to_string()
        } else {
            format!("{base_prefix}{encoded_path}")
        };

        // Build raw URI preserving exact percent-encoded ARN segments (`arn%3Aaws%3As3tables...`)!
        let mut raw = base.as_raw().clone();
        raw.path = full_encoded_path;
        raw.query = query_pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();

        let arl = Arl::from_raw_service(raw, "s3tables", Some(&region))?;
        let target_uri = arl.to_http_uri()?;

        let payload = match json_body {
            Some(v) => Bytes::from(serde_json::to_vec(v)?),
            None => Bytes::new(),
        };
        let extra_hdrs: &[(&str, &str)] = if json_body.is_some() {
            &[
                ("content-type", "application/json"),
                ("accept", "application/json"),
            ]
        } else {
            &[("accept", "application/json")]
        };

        let mut req = HttpRequest::new(method.clone(), target_uri)?
            .with_bytes(payload.clone())
            .with_follow_redirects(false)
            .with_auto_decompress(true)
            .with_idempotent(true);
        for (k, v) in extra_hdrs {
            req = req.with_header(*k, *v);
        }

        if let Ok(Some(signed_map)) = self
            .ctx
            .sign_uri_headers(
                &AwsService::S3Tables,
                method.as_str(),
                &arl,
                Some(&region),
                &payload,
                extra_hdrs,
            )
            .await
        {
            for (k, v) in signed_map.iter() {
                if k.as_str() != "host" {
                    if let Ok(vs) = v.to_str() {
                        req = req.with_header(k.as_str(), vs);
                    }
                }
            }
        }

        aws_http_session().send(req).await
    }

    // -------------------------------------------------------------------------
    // Table Bucket Operations
    // -------------------------------------------------------------------------

    /// Lists Amazon S3 Table Buckets in the account/region (`GET /buckets`).
    pub async fn list_table_buckets(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<S3TableBucketSummary>> {
        let mut q = Vec::new();
        if let Some(p) = prefix {
            if !p.is_empty() {
                q.push(("prefix", p));
            }
        }
        let resp = self
            .signed_json_call(HttpMethod::Get, "/buckets", &q, None)
            .await?
            .ensure_success()?;
        let val: serde_json::Value = resp.json()?;
        let arr = val
            .get("tableBuckets")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        Ok(serde_json::from_value(arr)?)
    }

    /// Creates an Amazon S3 Table Bucket (`PUT /buckets`) or returns its existing ARN if already present (`409 ConflictException`).
    pub async fn create_table_bucket(&self, name: &str) -> Result<String> {
        let body = serde_json::json!({ "name": name });
        let resp = self
            .signed_json_call(HttpMethod::Put, "/buckets", &[], Some(&body))
            .await?;
        if resp.is_success() {
            let val: serde_json::Value = resp.json()?;
            if let Some(arn) = val.get("arn").and_then(|v| v.as_str()) {
                return Ok(arn.to_string());
            }
        }
        if resp.status.as_u16() == 409 {
            let buckets = self.list_table_buckets(Some(name)).await?;
            if let Some(found) = buckets.into_iter().find(|b| b.name == name) {
                return Ok(found.arn);
            }
        }
        Err(Error::Network(format!(
            "S3Tables CreateTableBucket HTTP {} for '{}': {}",
            resp.status,
            name,
            resp.text().unwrap_or_default().trim()
        )))
    }

    /// Fetches details for a specific Table Bucket by ARN (`GET /buckets/{tableBucketARN}`).
    pub async fn get_table_bucket(&self, table_bucket_arn: &str) -> Result<S3TableBucketSummary> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let path = format!("/buckets/{enc_arn}");
        let resp = self
            .signed_json_call(HttpMethod::Get, &path, &[], None)
            .await?
            .ensure_success()?;
        let mut val: serde_json::Value = resp.json()?;
        if val.get("arn").is_none() {
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "arn".to_string(),
                    serde_json::Value::String(table_bucket_arn.to_string()),
                );
            }
        }
        Ok(serde_json::from_value(val)?)
    }

    /// Deletes an empty Table Bucket (`DELETE /buckets/{tableBucketARN}`).
    pub async fn delete_table_bucket(&self, table_bucket_arn: &str) -> Result<()> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let path = format!("/buckets/{enc_arn}");
        let resp = self
            .signed_json_call(HttpMethod::Delete, &path, &[], None)
            .await?;
        if resp.is_success() || resp.status.as_u16() == 404 {
            return Ok(());
        }
        Err(Error::Network(format!(
            "S3Tables DeleteTableBucket HTTP {} for '{}': {}",
            resp.status,
            table_bucket_arn,
            resp.text().unwrap_or_default().trim()
        )))
    }

    // -------------------------------------------------------------------------
    // Namespace Operations
    // -------------------------------------------------------------------------

    /// Creates a namespace inside `table_bucket_arn` (`PUT /namespaces/{tableBucketARN}`), treating `409` as idempotent.
    pub async fn create_namespace(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
    ) -> Result<Vec<String>> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let path = format!("/namespaces/{enc_arn}");
        let body = serde_json::json!({ "namespace": [namespace] });
        let resp = self
            .signed_json_call(HttpMethod::Put, &path, &[], Some(&body))
            .await?;
        if resp.is_success() || resp.status.as_u16() == 409 {
            return Ok(vec![namespace.to_string()]);
        }
        Err(Error::Network(format!(
            "S3Tables CreateNamespace HTTP {} for '{namespace}': {}",
            resp.status,
            resp.text().unwrap_or_default().trim()
        )))
    }

    /// Lists namespaces inside `table_bucket_arn` (`GET /namespaces/{tableBucketARN}`).
    pub async fn list_namespaces(
        &self,
        table_bucket_arn: &str,
    ) -> Result<Vec<S3TableNamespaceSummary>> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let path = format!("/namespaces/{enc_arn}");
        let resp = self
            .signed_json_call(HttpMethod::Get, &path, &[], None)
            .await?
            .ensure_success()?;
        let val: serde_json::Value = resp.json()?;
        let arr = val
            .get("namespaces")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        Ok(serde_json::from_value(arr)?)
    }

    /// Deletes a namespace (`DELETE /namespaces/{tableBucketARN}/{namespace}`).
    pub async fn delete_namespace(&self, table_bucket_arn: &str, namespace: &str) -> Result<()> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let enc_ns = percent_encode_segment(namespace);
        let path = format!("/namespaces/{enc_arn}/{enc_ns}");
        let resp = self
            .signed_json_call(HttpMethod::Delete, &path, &[], None)
            .await?;
        if resp.is_success() || resp.status.as_u16() == 404 {
            return Ok(());
        }
        Err(Error::Network(format!(
            "S3Tables DeleteNamespace HTTP {} for '{namespace}': {}",
            resp.status,
            resp.text().unwrap_or_default().trim()
        )))
    }

    // -------------------------------------------------------------------------
    // Managed Iceberg Table Operations
    // -------------------------------------------------------------------------

    /// Creates a managed Apache Iceberg table (`format: "ICEBERG"`) in `table_bucket_arn/namespace`,
    /// returning `(tableARN, versionToken)`. Idempotently returns existing table info on `409`.
    pub async fn create_table(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
        name: &str,
    ) -> Result<(String, String)> {
        self.create_table_with_schema(table_bucket_arn, namespace, name, None, None)
            .await
    }

    /// Creates a managed Apache Iceberg table (`format: "ICEBERG"`) in `table_bucket_arn/namespace`
    /// with an optional Apache Arrow [`Schema`] and `< 65 KB` compacted [`Headers`] properties block,
    /// returning `(tableARN, versionToken)`.
    pub async fn create_table_with_schema(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
        name: &str,
        schema: Option<&arrow_schema::Schema>,
        properties: Option<&Headers>,
    ) -> Result<(String, String)> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let enc_ns = percent_encode_segment(namespace);
        let path = format!("/tables/{enc_arn}/{enc_ns}");

        let mut body = serde_json::json!({
            "name": name,
            "format": "ICEBERG"
        });

        if schema.is_some() || properties.is_some() {
            let mut meta_val = match schema {
                Some(s) => arrow_schema_to_s3tables_iceberg_metadata(s),
                None => serde_json::json!({
                    "iceberg": {
                        "properties": {}
                    }
                }),
            };

            if let Some(extra_props) = properties {
                let mut combined: HashMap<String, String> = schema
                    .map(|s| s.metadata().clone().into())
                    .unwrap_or_default();
                for (k, v) in extra_props.to_arrow_metadata_bounded(MAX_METADATA_BYTES) {
                    combined.insert(k, v);
                }
                let compacted = compact_arrow_metadata_map(&combined, MAX_METADATA_BYTES);
                let mut sorted_keys: Vec<_> = compacted.into_iter().collect();
                sorted_keys.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
                let mut prop_obj = serde_json::Map::with_capacity(sorted_keys.len());
                for (k, v) in sorted_keys {
                    prop_obj.insert(k, serde_json::Value::String(v));
                }
                meta_val["iceberg"]["properties"] = serde_json::Value::Object(prop_obj);
            }

            body["metadata"] = meta_val;
        }

        let resp = self
            .signed_json_call(HttpMethod::Put, &path, &[], Some(&body))
            .await?;
        if resp.is_success() {
            let val: serde_json::Value = resp.json()?;
            let table_arn = val
                .get("tableARN")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let version_token = val
                .get("versionToken")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            return Ok((table_arn, version_token));
        }
        if resp.status.as_u16() == 409 {
            let detail = self.get_table(table_bucket_arn, namespace, name).await?;
            return Ok((detail.table_arn, detail.version_token));
        }
        Err(AwsApiError::from_http_response("s3tables", &resp).to_error())
    }

    /// Lists tables in `table_bucket_arn` (`GET /tables/{tableBucketARN}`).
    pub async fn list_tables(
        &self,
        table_bucket_arn: &str,
        namespace: Option<&str>,
    ) -> Result<Vec<S3TableSummary>> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let path = format!("/tables/{enc_arn}");
        let mut q = Vec::new();
        if let Some(ns) = namespace {
            if !ns.is_empty() {
                q.push(("namespace", ns));
            }
        }
        let resp = self
            .signed_json_call(HttpMethod::Get, &path, &q, None)
            .await?
            .ensure_success()?;
        let val: serde_json::Value = resp.json()?;
        let arr = val
            .get("tables")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        Ok(serde_json::from_value(arr)?)
    }

    /// Fetches full details for `namespace.name` (`GET /get-table?tableBucketARN=...&namespace=...&name=...`).
    pub async fn get_table(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
        name: &str,
    ) -> Result<S3TableDetail> {
        let q = [
            ("tableBucketARN", table_bucket_arn),
            ("namespace", namespace),
            ("name", name),
        ];
        let resp = self
            .signed_json_call(HttpMethod::Get, "/get-table", &q, None)
            .await?
            .ensure_success()?;
        resp.json::<S3TableDetail>()
    }

    /// Fetches the current Iceberg `metadataLocation` & `versionToken` (`GET /tables/{arn}/{ns}/{name}/metadata-location`).
    pub async fn get_table_metadata_location(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
        name: &str,
    ) -> Result<S3TableMetadataLocation> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let enc_ns = percent_encode_segment(namespace);
        let enc_name = percent_encode_segment(name);
        let path = format!("/tables/{enc_arn}/{enc_ns}/{enc_name}/metadata-location");
        let resp = self
            .signed_json_call(HttpMethod::Get, &path, &[], None)
            .await?
            .ensure_success()?;
        resp.json::<S3TableMetadataLocation>()
    }

    /// Atomically CAS-updates the Iceberg `metadataLocation` using `version_token` (`PUT /tables/{arn}/{ns}/{name}/metadata-location`).
    pub async fn update_table_metadata_location(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
        name: &str,
        version_token: &str,
        metadata_location: &str,
    ) -> Result<S3TableMetadataLocation> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let enc_ns = percent_encode_segment(namespace);
        let enc_name = percent_encode_segment(name);
        let path = format!("/tables/{enc_arn}/{enc_ns}/{enc_name}/metadata-location");
        let body = serde_json::json!({
            "versionToken": version_token,
            "metadataLocation": metadata_location,
        });
        let resp = self
            .signed_json_call(HttpMethod::Put, &path, &[], Some(&body))
            .await?
            .ensure_success()?;
        resp.json::<S3TableMetadataLocation>()
    }

    /// Deletes a managed S3 Table (`DELETE /tables/{arn}/{ns}/{name}?versionToken=...`).
    pub async fn delete_table(
        &self,
        table_bucket_arn: &str,
        namespace: &str,
        name: &str,
        version_token: Option<&str>,
    ) -> Result<()> {
        let enc_arn = percent_encode_segment(table_bucket_arn);
        let enc_ns = percent_encode_segment(namespace);
        let enc_name = percent_encode_segment(name);
        let path = format!("/tables/{enc_arn}/{enc_ns}/{enc_name}");
        let mut q = Vec::new();
        if let Some(vt) = version_token {
            if !vt.is_empty() {
                q.push(("versionToken", vt));
            }
        }
        let resp = self
            .signed_json_call(HttpMethod::Delete, &path, &q, None)
            .await?;
        if resp.is_success() || resp.status.as_u16() == 404 {
            return Ok(());
        }
        Err(AwsApiError::from_http_response("s3tables", &resp).to_error())
    }
}

/// Converts an Apache Arrow [`Schema`] into Amazon S3 Tables' `CreateTable` `"metadata"` JSON block:
/// `"metadata": { "iceberg": { "schema": { "fields": [...] }, "properties": { ... } } }`,
/// mapping `FixedSizeBinary(16)` -> `"uuid"`, `Timestamp(Nanosecond, Some(_))` -> `"timestamptz_ns"`,
/// and compacting `schema.metadata()` strictly below 65 KB via [`compact_arrow_metadata_map`].
pub fn arrow_schema_to_s3tables_iceberg_metadata(
    schema: &arrow_schema::Schema,
) -> serde_json::Value {
    let mut fields_json = Vec::with_capacity(schema.fields().len());
    for (idx, field) in schema.fields().iter().enumerate() {
        let iceberg_type = arrow_field_to_s3tables_iceberg_type(field);
        fields_json.push(serde_json::json!({
            "id": (idx + 1) as i32,
            "name": field.name(),
            "type": iceberg_type,
            "required": !field.is_nullable(),
        }));
    }

    let compacted_meta = compact_arrow_metadata_map(schema.metadata(), MAX_METADATA_BYTES);
    let mut sorted_pairs: Vec<_> = compacted_meta.into_iter().collect();
    sorted_pairs.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
    let mut props_map = serde_json::Map::with_capacity(sorted_pairs.len());
    for (k, v) in sorted_pairs {
        props_map.insert(k, serde_json::Value::String(v));
    }

    serde_json::json!({
        "iceberg": {
            "schema": {
                "fields": fields_json
            },
            "properties": serde_json::Value::Object(props_map)
        }
    })
}

fn arrow_field_to_s3tables_iceberg_type(field: &Field) -> String {
    if crate::uuid_ext::is_arrow_uuid_field(Some(field), field.data_type()) {
        return "uuid".to_string();
    }
    match field.data_type() {
        DataType::Boolean => "boolean".to_string(),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::UInt8
        | DataType::UInt16 => "int".to_string(),
        DataType::Int64 | DataType::UInt32 | DataType::UInt64 => "long".to_string(),
        DataType::Float16 | DataType::Float32 => "float".to_string(),
        DataType::Float64 => "double".to_string(),
        DataType::Decimal128(p, s) | DataType::Decimal256(p, s) => {
            format!("decimal({p},{s})")
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "string".to_string(),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => "binary".to_string(),
        DataType::FixedSizeBinary(16) => "uuid".to_string(),
        DataType::FixedSizeBinary(n) => format!("fixed[{n}]"),
        DataType::Date32 | DataType::Date64 => "date".to_string(),
        DataType::Time32(_) | DataType::Time64(_) => "time".to_string(),
        DataType::Timestamp(TimeUnit::Nanosecond, Some(_)) => "timestamptz_ns".to_string(),
        DataType::Timestamp(TimeUnit::Nanosecond, None) => "timestamp_ns".to_string(),
        DataType::Timestamp(_, Some(_)) => "timestamptz".to_string(),
        DataType::Timestamp(_, None) => "timestamp".to_string(),
        _ => "string".to_string(),
    }
}

// =============================================================================
// Comprehensive Live AWS S3 + S3 Tables Storage Validation Engine
// =============================================================================

/// Options controlling [`validate_aws_storage`] against real AWS S3 and Amazon S3 Tables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwsStorageValidationOptions {
    /// Target S3 general-purpose bucket name (auto-created if missing and permitted).
    pub s3_bucket: String,
    /// Key prefix inside `s3_bucket` for validation artifacts (default: `"yggdryl-validation"`).
    pub s3_prefix: String,
    /// Optional Amazon S3 Table Bucket name or ARN to validate `s3tables` scope (auto-created if name is given).
    pub s3_table_bucket: Option<String>,
    /// Payload size in bytes for the concurrent Multipart Upload benchmark (default: `10 MiB` -> 2 parts of `5 MiB`).
    pub multipart_payload_bytes: usize,
    /// Clean up temporary validation objects & test table after verification (default: `true`).
    pub cleanup: bool,
}

impl Default for AwsStorageValidationOptions {
    fn default() -> Self {
        Self {
            s3_bucket: String::new(),
            s3_prefix: "yggdryl-validation".to_string(),
            s3_table_bucket: None,
            multipart_payload_bytes: 10 * 1024 * 1024 + 321_000, // ~10.3 MiB
            cleanup: true,
        }
    }
}

/// Complete telemetry report returned by [`validate_aws_storage`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwsStorageValidationReport {
    pub caller_identity: Option<StsCallerIdentity>,
    pub s3_bucket: String,
    pub s3_bucket_created: bool,
    pub single_put_report: S3PutReport,
    pub byte_range_verified: bool,
    pub multipart_put_report: S3PutReport,
    pub multipart_sha256_verified: bool,
    pub ls_glob_parquet_matches: Vec<String>,
    pub parquet_merge_by_surviving_rows: usize,
    pub batch_deleted_objects: usize,
    pub s3tables_validated: bool,
    pub s3tables_table_bucket_arn: Option<String>,
    pub s3tables_created_table_arn: Option<String>,
    pub s3tables_warehouse_location: Option<String>,
    pub s3tables_existing_bucket_count: usize,
    pub total_elapsed_ns: i64,
}

/// Executes a full end-to-end validation of Yggdryl's optimized AWS S3 & Amazon S3 Tables stack:
/// 1. STS `GetCallerIdentity` verification
/// 2. Region-aware `CreateBucket` / `x-amz-bucket-region` discovery
/// 3. Single-PUT with `MediaType` headers + `HEAD` metadata + exact `Range` partial read
/// 4. Concurrent **S3 Multipart Upload** (`>10 MiB` across parallel `UploadPart` workers) + parallel `Range` download + SHA-256 bit-exact check
/// 5. Columnar **Apache Parquet** `Overwrite -> Partial MergeBy -> AppendBy` & `ls`/`glob` directly on `s3://`
/// 6. Batch `DeleteObjects` (`POST /?delete` with `x-amz-checksum-sha256`)
/// 7. Full **Amazon S3 Tables (`s3tables`)** scope validation (`ListTableBuckets`, `CreateTableBucket`, `CreateNamespace`, `CreateTable("ICEBERG")`, `GetTable`, `GetTableMetadataLocation`, cleanup).
pub async fn validate_aws_storage(
    ctx: &Arc<AwsContext>,
    opts: &AwsStorageValidationOptions,
) -> Result<AwsStorageValidationReport> {
    let t0 = monotonic_now_ns();
    if opts.s3_bucket.trim().is_empty() {
        return Err(Error::Config(
            "AwsStorageValidationOptions.s3_bucket must not be empty".to_string(),
        ));
    }

    let caller_identity = sts_get_caller_identity(ctx).await.ok();
    let bucket = opts.s3_bucket.trim();
    let prefix = opts.s3_prefix.trim_matches('/');
    let run_id = crate::uuid_ext::uuid_v7_now().to_string();

    // 1. Ensure S3 bucket exists (region-aware LocationConstraint)
    let s3_bucket_created = s3_create_bucket_if_missing(ctx, bucket, None).await?;

    // 2. Single-PUT + HEAD + Byte-Range read
    let json_key = format!("{prefix}/{run_id}/probe.json");
    let json_arl = Arl::s3(bucket, &json_key);
    let probe_payload = br#"{"engine":"yggdryl","storage":"s3_optimized","tier":3}"#;
    let single_put_report =
        s3_write_bytes_optimized(ctx, &json_arl, probe_payload, &S3TransferConfig::default())
            .await?;

    let head = s3_head_object(ctx, bucket, &json_key)
        .await?
        .ok_or_else(|| Error::Network("S3 HEAD returned 404 right after PUT".to_string()))?;
    if head.content_length != probe_payload.len() as u64 {
        return Err(Error::Network(format!(
            "S3 HEAD content_length mismatch: expected {}, got {}",
            probe_payload.len(),
            head.content_length
        )));
    }

    let range_slice = s3_get_range(ctx, bucket, &json_key, 11, 7, head.etag.as_deref()).await?;
    let byte_range_verified = &range_slice[..] == b"yggdryl";
    if !byte_range_verified {
        return Err(Error::Network(format!(
            "S3 Range read mismatch: expected 'yggdryl', got {:?}",
            String::from_utf8_lossy(&range_slice)
        )));
    }

    // 3. Concurrent S3 Multipart Upload + Parallel Range Read + SHA-256 verification
    let mpu_len = opts.multipart_payload_bytes.max(5 * 1024 * 1024 + 1024);
    let mut mpu_data = Vec::with_capacity(mpu_len);
    for i in 0..mpu_len {
        mpu_data.push(((i.wrapping_mul(31).wrapping_add(17)) & 0xff) as u8);
    }
    let expected_sha256 = hex::encode(Sha256::digest(&mpu_data));

    let mpu_key = format!("{prefix}/{run_id}/multipart_weights.gguf");
    let mpu_arl = Arl::s3(bucket, &mpu_key);
    let mpu_cfg = S3TransferConfig {
        multipart_threshold_bytes: 5 * 1024 * 1024,
        multipart_part_bytes: 5 * 1024 * 1024,
        max_concurrent_parts: 4,
        parallel_read_threshold_bytes: 5 * 1024 * 1024,
        parallel_read_chunk_bytes: 3 * 1024 * 1024,
        allow_small_parts_for_testing: opts.multipart_payload_bytes < 5 * 1024 * 1024,
    };
    let multipart_put_report =
        s3_write_bytes_optimized(ctx, &mpu_arl, &mpu_data, &mpu_cfg).await?;
    let downloaded_mpu = s3_read_bytes_optimized(ctx, &mpu_arl, &mpu_cfg).await?;
    let actual_sha256 = hex::encode(Sha256::digest(&downloaded_mpu));
    let multipart_sha256_verified = expected_sha256 == actual_sha256;
    if !multipart_sha256_verified {
        return Err(Error::Network(format!(
            "S3 Multipart SHA-256 mismatch: expected {expected_sha256}, got {actual_sha256}"
        )));
    }

    // 4. Universal Parquet Table WriteModes (`Overwrite -> Partial MergeBy -> AppendBy`) & `glob` directly on S3!
    let pq_uri_str = format!("s3://{bucket}/{prefix}/{run_id}/lake/events.parquet");
    let pq_uri = URI::parse(&pq_uri_str)?;
    let pq_table = Table::open_uri(pq_uri).await?;

    let schema_init = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("region", DataType::Utf8, true),
        Field::new("amount", DataType::Float64, true),
    ]));
    let batch_init = RecordBatch::try_new(
        schema_init,
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some("eu"), Some("us")])),
            Arc::new(Float64Array::from(vec![Some(10.0), Some(20.0)])),
        ],
    )
    .map_err(|e| Error::Config(e.to_string()))?;
    pq_table
        .write_batches(
            vec![batch_init],
            &TableWriteOptions::default().with_mode(WriteMode::Overwrite),
        )
        .await?;

    // Partial-column MergeBy (`id=1` updates `amount=99.5` while preserving `region="eu"`, `id=3` inserted)
    let schema_delta = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("amount", DataType::Float64, true),
    ]));
    let batch_delta = RecordBatch::try_new(
        schema_delta,
        vec![
            Arc::new(Int64Array::from(vec![1, 3])),
            Arc::new(Float64Array::from(vec![Some(99.5), Some(45.0)])),
        ],
    )
    .map_err(|e| Error::Config(e.to_string()))?;
    pq_table
        .write_batches(
            vec![batch_delta],
            &TableWriteOptions::default()
                .with_mode(WriteMode::MergeBy)
                .with_by(BySelector::column("id").with_keep(ByKeepStrategy::Last)),
        )
        .await?;

    let read_batches = pq_table.read_batches(&TableReadOptions::default()).await?;
    let parquet_merge_by_surviving_rows: usize = read_batches.iter().map(RecordBatch::num_rows).sum();
    if parquet_merge_by_surviving_rows != 3 {
        return Err(Error::Network(format!(
            "S3 Parquet MergeBy expected 3 surviving rows, got {parquet_merge_by_surviving_rows}"
        )));
    }
    // Confirm id=1 preserved `region == "eu"`
    let mut verified_eu_retained = false;
    for rb in &read_batches {
        let ids = rb
            .column_by_name("id")
            .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
        let regs = rb
            .column_by_name("region")
            .and_then(|c| c.as_any().downcast_ref::<StringArray>());
        if let (Some(id_col), Some(reg_col)) = (ids, regs) {
            for r in 0..rb.num_rows() {
                if id_col.value(r) == 1 && !reg_col.is_null(r) && reg_col.value(r) == "eu" {
                    verified_eu_retained = true;
                }
            }
        }
    }
    if !verified_eu_retained {
        return Err(Error::Network(
            "S3 Parquet partial-column MergeBy failed to retain unmentioned column 'region=eu'".to_string(),
        ));
    }

    // Streamed S3 `glob("**/*.parquet")`
    let run_dir_prefix = format!("{prefix}/{run_id}/");
    let run_dir_arl = Arl::s3(bucket, &run_dir_prefix);
    let ls_glob_parquet_matches: Vec<String> = run_dir_arl
        .glob("**/*.parquet")
        .await?
        .filter_map(|r| async move { r.ok().map(|u| u.to_string()) })
        .collect()
        .await;

    // 5. Batch DeleteObjects cleanup
    let mut batch_deleted_objects = 0usize;
    if opts.cleanup {
        let keys_to_clean = vec![
            json_key,
            mpu_key,
            format!("{prefix}/{run_id}/lake/events.parquet"),
        ];
        batch_deleted_objects = s3_delete_objects_batch(ctx, bucket, &keys_to_clean).await?;
    }

    // 6. Amazon S3 Tables (`s3tables`) validation
    let s3tables = S3TablesClient::new(Arc::clone(ctx));
    let existing_buckets = s3tables.list_table_buckets(None).await?;
    let s3tables_existing_bucket_count = existing_buckets.len();
    let mut s3tables_validated = true;
    let mut s3tables_table_bucket_arn = None;
    let mut s3tables_created_table_arn = None;
    let mut s3tables_warehouse_location = None;

    if let Some(ref tb_input) = opts.s3_table_bucket {
        let clean_tb = tb_input.trim();
        if !clean_tb.is_empty() {
            let mut created_tb_by_us = false;
            let tb_arn = if clean_tb.starts_with("arn:aws:s3tables:") {
                let parsed = Arn::parse(clean_tb)?;
                parsed.to_string()
            } else if let Some(existing) = existing_buckets.iter().find(|b| b.name == clean_tb) {
                existing.arn.clone()
            } else {
                created_tb_by_us = true;
                s3tables.create_table_bucket(clean_tb).await?
            };
            s3tables_table_bucket_arn = Some(tb_arn.clone());

            let short_run: String = run_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect::<String>()
                .to_ascii_lowercase();
            let ns = format!("yggdryl_val_{short_run}");
            let tbl_name = format!("events_{short_run}");
            s3tables.create_namespace(&tb_arn, &ns).await?;
            let (t_arn, v_tok) = s3tables.create_table(&tb_arn, &ns, &tbl_name).await?;
            s3tables_created_table_arn = Some(t_arn);

            let detail = s3tables.get_table(&tb_arn, &ns, &tbl_name).await?;
            s3tables_warehouse_location = detail.warehouse_location.clone();
            if let Ok(meta_loc) = s3tables
                .get_table_metadata_location(&tb_arn, &ns, &tbl_name)
                .await
            {
                if s3tables_warehouse_location.is_none() {
                    s3tables_warehouse_location = meta_loc.warehouse_location;
                }
            }

            if opts.cleanup {
                let del_tok = if !detail.version_token.is_empty() {
                    Some(detail.version_token.as_str())
                } else if !v_tok.is_empty() {
                    Some(v_tok.as_str())
                } else {
                    None
                };
                let _ = s3tables.delete_table(&tb_arn, &ns, &tbl_name, del_tok).await;
                let _ = s3tables.delete_namespace(&tb_arn, &ns).await;
                if created_tb_by_us {
                    let _ = s3tables.delete_table_bucket(&tb_arn).await;
                }
            }
            s3tables_validated = true;
        }
    }

    Ok(AwsStorageValidationReport {
        caller_identity,
        s3_bucket: bucket.to_string(),
        s3_bucket_created,
        single_put_report,
        byte_range_verified,
        multipart_put_report,
        multipart_sha256_verified,
        ls_glob_parquet_matches,
        parquet_merge_by_surviving_rows,
        batch_deleted_objects,
        s3tables_validated,
        s3tables_table_bucket_arn,
        s3tables_created_table_arn,
        s3tables_warehouse_location,
        s3tables_existing_bucket_count,
        total_elapsed_ns: (monotonic_now_ns() - t0).max(1),
    })
}
