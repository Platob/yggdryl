//! Pure-Rust AWS Signature Version 4 request signer for S3, Bedrock, and SageMaker.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::aws::AwsConfig;
use crate::error::{Error, Result};
use crate::uri::BaseURI;

type HmacSha256 = Hmac<Sha256>;

/// Signs HTTP requests with AWS Signature Version 4 (`AWS4-HMAC-SHA256`).
#[derive(Debug, Clone)]
pub struct AwsSigV4 {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    region: String,
}

impl AwsSigV4 {
    /// Constructs a signer from explicit credentials and region.
    pub fn new(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token,
            region: region.into(),
        }
    }

    /// Builds a signer from `AwsConfig` when credentials are configured.
    pub fn from_config(config: &AwsConfig) -> Option<Self> {
        Some(Self::new(
            config.access_key_id.clone()?,
            config.secret_access_key.clone()?,
            config.session_token.clone(),
            config.region.clone(),
        ))
    }

    /// Computes signed headers including `authorization`, `x-amz-date`, and `x-amz-content-sha256`.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_headers(
        &self,
        service: &str,
        method: &str,
        host: &str,
        canonical_uri: &str,
        canonical_query: &str,
        payload: &[u8],
        timestamp: DateTime<Utc>,
        extra_headers: &[(&str, &str)],
    ) -> Result<BTreeMap<String, String>> {
        let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = timestamp.format("%Y%m%d").to_string();
        let payload_hash = hex::encode(Sha256::digest(payload));

        let mut headers = BTreeMap::new();
        headers.insert("host".to_string(), host.to_string());
        headers.insert("x-amz-date".to_string(), amz_date.clone());
        headers.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
        if let Some(token) = &self.session_token {
            headers.insert("x-amz-security-token".to_string(), token.clone());
        }
        for (k, v) in extra_headers {
            headers.insert(k.to_ascii_lowercase(), (*v).to_string());
        }

        let canonical_headers: String = headers
            .iter()
            .map(|(k, v)| format!("{k}:{}\n", v.trim()))
            .collect();
        let signed_headers: String = headers.keys().cloned().collect::<Vec<_>>().join(";");
        let normalized_uri = canonicalize_sigv4_uri_path(service, canonical_uri);

        let canonical_request = format!(
            "{method}\n{normalized_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));

        let credential_scope = format!("{date_stamp}/{}/{service}/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}"
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", self.secret_access_key).as_bytes(),
            date_stamp.as_bytes(),
        )?;
        let k_region = hmac_sha256(&k_date, self.region.as_bytes())?;
        let k_service = hmac_sha256(&k_region, service.as_bytes())?;
        let k_signing = hmac_sha256(&k_service, b"aws4_request")?;
        let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes())?);

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key_id
        );
        headers.insert("authorization".to_string(), authorization);
        Ok(headers)
    }

    /// Signs any `BaseURI` (`Arl`, `Url`, `URI`) using its authority `host_header()`, `path()`, and `canonical_query()`.
    pub fn sign_uri(
        &self,
        service: &str,
        method: &str,
        uri: &dyn BaseURI,
        payload: &[u8],
        timestamp: DateTime<Utc>,
        extra_headers: &[(&str, &str)],
    ) -> Result<BTreeMap<String, String>> {
        let host = uri.host_header().unwrap_or_default();
        let canonical_query = uri.canonical_query();
        self.sign_headers(
            service,
            method,
            &host,
            uri.path(),
            &canonical_query,
            payload,
            timestamp,
            extra_headers,
        )
    }
}

/// Normalizes `wire_path` into the AWS SigV4 `CanonicalURI`:
/// - `service == "s3"`: Single RFC-3986 encoding (preserving existing `%HH` escapes with uppercase hex).
/// - All other AWS services (`s3tables`, `bedrock`, `sagemaker`, `sts`, `glue`, ...): AWS SigV4
///   standard double-URI-encoding of each `/` segment on the HTTP wire path (`%3A` -> `%253A`, `%2F` -> `%252F`, `:` -> `%3A`).
pub fn canonicalize_sigv4_uri_path(service: &str, wire_path: &str) -> String {
    if wire_path.is_empty() {
        return "/".to_string();
    }
    let ensured = if wire_path.starts_with('/') {
        std::borrow::Cow::Borrowed(wire_path)
    } else {
        std::borrow::Cow::Owned(format!("/{wire_path}"))
    };
    if service.eq_ignore_ascii_case("s3") {
        ensured
            .split('/')
            .map(single_encode_sigv4_segment)
            .collect::<Vec<_>>()
            .join("/")
    } else {
        ensured
            .split('/')
            .map(crate::uri::percent_encode_segment)
            .collect::<Vec<_>>()
            .join("/")
    }
}

fn single_encode_sigv4_segment(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
            i += 1;
        } else if b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push((bytes[i + 1] as char).to_ascii_uppercase());
            out.push((bytes[i + 2] as char).to_ascii_uppercase());
            i += 3;
        } else {
            out.push_str(&format!("%{b:02X}"));
            i += 1;
        }
    }
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|e| Error::Config(format!("invalid HMAC key: {e}")))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}
