//! Explicit structured AWS API error decoder (`AwsApiError`, `AwsErrorKind`) parsing both
//! AWS Query/S3 XML error payloads and AWS REST-JSON / JSON-RPC error payloads + `x-amz-*` /
//! `x-amzn-*` response headers with actionable remediation hints and optimistic `NotFound` I/O mapping.

use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::http::{HttpHeaders, HttpResponse, HttpStatus};

/// Normalized classification of an upstream AWS service failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwsErrorKind {
    /// Caller lacks IAM / resource-policy permission (`AccessDenied`, `AccessDeniedException`, `403`).
    AccessDenied,
    /// Temporary STS / SSO credentials have expired (`ExpiredToken`, `ExpiredTokenException`).
    ExpiredCredentials,
    /// SigV4 signature, access key ID, or clock skew mismatch (`SignatureDoesNotMatch`, `InvalidClientTokenId`).
    InvalidSignature,
    /// Requested bucket, object, table, namespace, user, role, policy, or model does not exist (`404`, `NoSuchKey`, `NoSuchEntity`).
    NotFound,
    /// Resource already exists (`409`, `EntityAlreadyExists`, `BucketAlreadyOwnedByYou`, `ConflictException`).
    AlreadyExists,
    /// S3 bucket or regional endpoint resides in a different AWS region (`301`, `307`, `AuthorizationHeaderMalformed`).
    RegionMismatch {
        /// Authoritative AWS region discovered from `x-amz-bucket-region`, `<Region>`, `<Endpoint>`, or error message.
        expected_region: Option<String>,
    },
    /// Rate limit or throughput quota exceeded (`429`, `ThrottlingException`, `SlowDown`).
    Throttling,
    /// Transient upstream AWS 5xx outage (`500`, `502`, `503`, `504`, `ServiceUnavailable`, `InternalError`).
    ServiceUnavailable,
    /// Malformed request parameter, schema, or policy document (`400`, `ValidationException`, `MalformedPolicyDocument`).
    Validation,
    /// Uncategorized AWS API failure.
    Other,
}

/// Structured AWS API error parsed from XML or REST-JSON payloads and `x-amz-*` / `x-amzn-*` headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwsApiError {
    /// Target AWS service name (`"s3"`, `"s3tables"`, `"iam"`, `"sts"`, `"sso"`, `"sso-oidc"`, `"bedrock"`, `"sagemaker"`).
    pub service: String,
    /// HTTP status code (`400`, `403`, `404`, `409`, `429`, `500`, ...).
    pub status: u16,
    /// Normalized AWS error code (`"AccessDeniedException"`, `"NoSuchKey"`, `"ExpiredToken"`, ...).
    pub code: String,
    /// Human-readable error message extracted from the payload.
    pub message: String,
    /// Semantic error classification.
    pub kind: AwsErrorKind,
    /// Upstream AWS request ID (`x-amzn-requestid`, `x-amz-request-id`, or `<RequestId>`).
    pub request_id: Option<String>,
    /// Optional bucket/endpoint region (`x-amz-bucket-region`, `<Region>`, or `<Endpoint>`).
    pub bucket_region: Option<String>,
    /// Optional specific IAM action extracted from `"not authorized to perform: <action>"`.
    pub missing_action: Option<String>,
    /// Optional actionable CLI/config remediation hint.
    pub remediation_hint: Option<String>,
}

impl AwsApiError {
    /// Decodes an `AwsApiError` directly from an [`HttpResponse`].
    pub fn from_http_response(service: &str, resp: &HttpResponse) -> Self {
        Self::parse(service, resp.status.as_u16(), Some(&resp.headers), &resp.body)
    }

    /// Decodes an `AwsApiError` from raw status, optional [`HttpHeaders`], and wire body bytes
    /// (auto-detecting AWS Query `<ErrorResponse>`, S3 `<Error>`, REST-JSON, and OIDC JSON formats).
    pub fn parse(
        service: &str,
        status: u16,
        headers: Option<&HttpHeaders>,
        body: &[u8],
    ) -> Self {
        let mut header_code: Option<String> = None;
        let mut request_id: Option<String> = None;
        let mut bucket_region: Option<String> = None;

        if let Some(hdrs) = headers {
            if let Some(raw_err_type) = hdrs.get("x-amzn-errortype") {
                let cleaned = normalize_aws_error_code(raw_err_type);
                if !cleaned.is_empty() {
                    header_code = Some(cleaned);
                }
            }
            request_id = hdrs
                .get("x-amzn-requestid")
                .or_else(|| hdrs.get("x-amz-request-id"))
                .or_else(|| hdrs.get("x-amz-id-2"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            bucket_region = hdrs
                .amz_bucket_region()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
        }

        let raw_text = String::from_utf8_lossy(body);
        let trimmed = raw_text.trim();

        let mut body_code: Option<String> = None;
        let mut body_message: Option<String> = None;

        if trimmed.starts_with('{') {
            if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                body_code = json_val
                    .get("__type")
                    .or_else(|| json_val.get("code"))
                    .or_else(|| json_val.get("Code"))
                    .or_else(|| json_val.get("errorCode"))
                    .or_else(|| json_val.get("error"))
                    .and_then(|v| v.as_str())
                    .map(normalize_aws_error_code)
                    .filter(|s| !s.is_empty());

                body_message = json_val
                    .get("message")
                    .or_else(|| json_val.get("Message"))
                    .or_else(|| json_val.get("error_description"))
                    .or_else(|| json_val.get("errorMessage"))
                    .or_else(|| json_val.get("detail"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);

                if request_id.is_none() {
                    request_id = json_val
                        .get("requestId")
                        .or_else(|| json_val.get("RequestId"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                }
            }
        } else if trimmed.starts_with('<')
            || trimmed.contains("<Error>")
            || trimmed.contains("<ErrorResponse")
        {
            let err_scope = extract_xml_tag_raw(trimmed, "Error").unwrap_or(trimmed);
            body_code = extract_xml_tag_unescaped(err_scope, "Code")
                .map(|c| normalize_aws_error_code(&c))
                .filter(|s| !s.is_empty());
            body_message = extract_xml_tag_unescaped(err_scope, "Message")
                .map(|m| m.trim().to_string())
                .filter(|s| !s.is_empty());

            if request_id.is_none() {
                request_id = extract_xml_tag_unescaped(trimmed, "RequestId")
                    .or_else(|| extract_xml_tag_unescaped(trimmed, "RequestID"))
                    .map(|r| r.trim().to_string())
                    .filter(|s| !s.is_empty());
            }
            if bucket_region.is_none() {
                bucket_region = extract_xml_tag_unescaped(err_scope, "Region")
                    .map(|r| r.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        extract_xml_tag_unescaped(err_scope, "Endpoint")
                            .and_then(|ep| extract_region_from_s3_endpoint(&ep))
                    });
            }
        }

        let code = body_code
            .or(header_code)
            .unwrap_or_else(|| fallback_code_for_status(status));

        let message = body_message.unwrap_or_else(|| {
            if !trimmed.is_empty() && !trimmed.starts_with('<') {
                trimmed.to_string()
            } else {
                HttpStatus(status).to_string()
            }
        });

        if bucket_region.is_none() {
            bucket_region = extract_expected_region_from_message(&message);
        }

        let kind = classify_aws_error(status, &code, &message, bucket_region.as_deref());
        let missing_action = extract_unauthorized_iam_action(&message);
        let remediation_hint =
            build_remediation_hint(&kind, &code, &message, missing_action.as_deref());

        Self {
            service: service.to_string(),
            status,
            code,
            message,
            kind,
            request_id,
            bucket_region,
            missing_action,
            remediation_hint,
        }
    }

    /// True if this error represents a missing resource (`404`, `NoSuchKey`, `NoSuchBucket`, `NoSuchEntity`, `ResourceNotFoundException`).
    pub fn is_not_found(&self) -> bool {
        matches!(self.kind, AwsErrorKind::NotFound)
    }

    /// True if this error represents an idempotent conflict / already-existing resource (`409`, `EntityAlreadyExists`, `ConflictException`).
    pub fn is_already_exists(&self) -> bool {
        matches!(self.kind, AwsErrorKind::AlreadyExists)
    }

    /// True if this error is transient and safe to retry with backoff (`Throttling` or `ServiceUnavailable`).
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            AwsErrorKind::Throttling | AwsErrorKind::ServiceUnavailable
        )
    }

    /// Converts this structured AWS API error into Yggdryl's unified [`Error`],
    /// mapping [`AwsErrorKind::NotFound`] to `Error::Io(io::ErrorKind::NotFound)` to power optimistic 0-HEAD I/O!
    pub fn to_error(&self) -> Error {
        match &self.kind {
            AwsErrorKind::NotFound => {
                Error::Io(io::Error::new(io::ErrorKind::NotFound, self.to_string()))
            }
            AwsErrorKind::ExpiredCredentials
            | AwsErrorKind::InvalidSignature
            | AwsErrorKind::Validation => Error::Config(self.to_string()),
            AwsErrorKind::AccessDenied
            | AwsErrorKind::AlreadyExists
            | AwsErrorKind::RegionMismatch { .. }
            | AwsErrorKind::Throttling
            | AwsErrorKind::ServiceUnavailable
            | AwsErrorKind::Other => Error::Network(self.to_string()),
        }
    }

    /// Converts this structured AWS API error into an `Error::Engine(...)` (preserving `io::ErrorKind::NotFound` for missing models/resources).
    pub fn to_engine_error(&self) -> Error {
        if self.is_not_found() {
            Error::Io(io::Error::new(io::ErrorKind::NotFound, self.to_string()))
        } else {
            Error::Engine(self.to_string())
        }
    }
}

impl fmt::Display for AwsApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AWS {} HTTP {} ({}): {}",
            self.service, self.status, self.code, self.message
        )?;
        if let Some(ref req_id) = self.request_id {
            write!(f, " [request_id={req_id}]")?;
        }
        if let Some(ref hint) = self.remediation_hint {
            write!(f, " — {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AwsApiError {}

impl From<AwsApiError> for Error {
    fn from(err: AwsApiError) -> Self {
        err.to_error()
    }
}

/// Ensures `resp` succeeded (`2xx`), otherwise decodes an [`AwsApiError`] and converts it via [`AwsApiError::to_error`].
pub fn ensure_aws_response_success(service: &str, resp: HttpResponse) -> Result<HttpResponse> {
    if resp.is_success() {
        Ok(resp)
    } else {
        Err(AwsApiError::from_http_response(service, &resp).to_error())
    }
}

/// Strips Coral namespace prefixes (`com.amazon.coral.service#`) and URI suffixes (`:http://...`) from AWS error type headers/fields.
pub fn normalize_aws_error_code(raw: &str) -> String {
    let trimmed = raw.trim();
    let after_hash = match trimmed.rsplit_once('#') {
        Some((_, right)) => right.trim(),
        None => trimmed,
    };
    let before_colon = match after_hash.split_once(':') {
        Some((left, _)) => left.trim(),
        None => after_hash,
    };
    before_colon.to_string()
}

/// Extracts `<action>` from AWS IAM error messages containing `"not authorized to perform: <action>"`.
pub fn extract_unauthorized_iam_action(message: &str) -> Option<String> {
    let needle = "not authorized to perform:";
    let lower = message.to_ascii_lowercase();
    let idx = lower.find(needle)?;
    let after = message[idx + needle.len()..].trim_start();
    let action: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '*' | '-' | '_'))
        .collect();
    let cleaned = action.trim_matches(':').to_string();
    if cleaned.contains(':') && cleaned.len() >= 3 {
        Some(cleaned)
    } else {
        None
    }
}

fn extract_expected_region_from_message(message: &str) -> Option<String> {
    for marker in ["expecting '", "expecting \"", "region: '"] {
        if let Some(pos) = message.find(marker) {
            let after = &message[pos + marker.len()..];
            let end_quote = if marker.ends_with('"') { '"' } else { '\'' };
            if let Some(end) = after.find(end_quote) {
                let cand = after[..end].trim();
                if !cand.is_empty() && cand.contains('-') {
                    return Some(cand.to_string());
                }
            }
        }
    }
    None
}

fn extract_region_from_s3_endpoint(ep: &str) -> Option<String> {
    let parts: Vec<&str> = ep.trim().split('.').collect();
    let pos = parts
        .iter()
        .position(|p| p.eq_ignore_ascii_case("s3") || p.to_ascii_lowercase().starts_with("s3-"))?;
    let cand = *parts.get(pos + 1)?;
    if !cand.eq_ignore_ascii_case("amazonaws") && !cand.is_empty() {
        Some(cand.to_string())
    } else {
        None
    }
}

fn fallback_code_for_status(status: u16) -> String {
    match status {
        301 => "PermanentRedirect".to_string(),
        307 => "TemporaryRedirect".to_string(),
        400 => "BadRequest".to_string(),
        401 => "Unauthorized".to_string(),
        403 => "AccessDenied".to_string(),
        404 => "NotFound".to_string(),
        409 => "Conflict".to_string(),
        429 => "TooManyRequests".to_string(),
        500 => "InternalError".to_string(),
        503 => "ServiceUnavailable".to_string(),
        other => format!("Http{other}"),
    }
}

fn classify_aws_error(
    status: u16,
    code: &str,
    message: &str,
    bucket_region: Option<&str>,
) -> AwsErrorKind {
    let cl = code.to_ascii_lowercase();
    let ml = message.to_ascii_lowercase();

    if matches!(
        cl.as_str(),
        "expiredtoken"
            | "expiredtokenexception"
            | "expired_token"
            | "tokenrefreshrequired"
    ) || ml.contains("token has expired")
        || ml.contains("security token included in the request is expired")
    {
        return AwsErrorKind::ExpiredCredentials;
    }

    if matches!(
        cl.as_str(),
        "signaturedoesnotmatch"
            | "invalidsignatureexception"
            | "invalidsignature"
            | "incompletesignature"
            | "invalidclienttokenid"
            | "unrecognizedclientexception"
            | "missingauthenticationtoken"
            | "invalidaccesskeyid"
    ) {
        return AwsErrorKind::InvalidSignature;
    }

    if matches!(
        cl.as_str(),
        "permanentredirect"
            | "temporaryredirect"
            | "authorizationheadermalformed"
            | "illegallocationconstraintexception"
    ) && (bucket_region.is_some()
        || matches!(status, 301 | 307)
        || (ml.contains("region") && (ml.contains("wrong") || ml.contains("expecting"))))
    {
        return AwsErrorKind::RegionMismatch {
            expected_region: bucket_region.map(ToString::to_string),
        };
    }

    if matches!(status, 301 | 307) && bucket_region.is_some() {
        return AwsErrorKind::RegionMismatch {
            expected_region: bucket_region.map(ToString::to_string),
        };
    }

    if matches!(
        cl.as_str(),
        "nosuchkey"
            | "nosuchbucket"
            | "nosuchupload"
            | "notfound"
            | "notfoundexception"
            | "resourcenotfoundexception"
            | "nosuchentity"
            | "nosuchentityexception"
            | "404"
    ) || status == 404
    {
        return AwsErrorKind::NotFound;
    }

    if matches!(
        cl.as_str(),
        "accessdenied"
            | "accessdeniedexception"
            | "unauthorizedoperation"
            | "forbidden"
            | "notauthorized"
            | "notauthorizedexception"
            | "accountproblem"
            | "allaccessdisabled"
    ) || status == 403
    {
        return AwsErrorKind::AccessDenied;
    }

    if matches!(
        cl.as_str(),
        "bucketalreadyownedbyyou"
            | "bucketalreadyexists"
            | "entityalreadyexists"
            | "entityalreadyexistsexception"
            | "alreadyexistsexception"
            | "resourceinuseexception"
            | "conflictexception"
            | "conflict"
    ) || status == 409
    {
        return AwsErrorKind::AlreadyExists;
    }

    if matches!(
        cl.as_str(),
        "throttling"
            | "throttlingexception"
            | "toomanyrequests"
            | "toomanyrequestsexception"
            | "slowdown"
            | "slow_down"
            | "provisionedthroughputexceededexception"
            | "requestlimitexceeded"
            | "servicequotaexceededexception"
    ) || status == 429
    {
        return AwsErrorKind::Throttling;
    }

    if matches!(
        cl.as_str(),
        "serviceunavailable"
            | "serviceunavailableexception"
            | "internalerror"
            | "internalservererror"
            | "internalfailure"
    ) || matches!(status, 500 | 502 | 503 | 504)
    {
        return AwsErrorKind::ServiceUnavailable;
    }

    if matches!(
        cl.as_str(),
        "validationerror"
            | "validationexception"
            | "invalidparametervalue"
            | "invalidparameterexception"
            | "invalidargument"
            | "malformedxml"
            | "malformedpolicy"
            | "malformedpolicydocument"
            | "serializationexception"
            | "badrequest"
            | "badrequestexception"
    ) || status == 400
    {
        return AwsErrorKind::Validation;
    }

    AwsErrorKind::Other
}

fn build_remediation_hint(
    kind: &AwsErrorKind,
    _code: &str,
    message: &str,
    missing_action: Option<&str>,
) -> Option<String> {
    match kind {
        AwsErrorKind::AccessDenied => {
            if let Some(action) = missing_action {
                Some(format!(
                    "Hint: run 'yggdryl aws iam ensure-permissions' to grant missing action '{action}'"
                ))
            } else if message.to_ascii_lowercase().contains("explicit deny") {
                Some(
                    "Hint: blocked by an explicit IAM Deny statement; inspect policies via 'yggdryl aws iam get-user'"
                        .to_string(),
                )
            } else {
                Some(
                    "Hint: run 'yggdryl aws iam ensure-permissions' to verify required IAM actions"
                        .to_string(),
                )
            }
        }
        AwsErrorKind::ExpiredCredentials => Some(
            "Hint: credentials expired; refresh via 'yggdryl aws sso login' or check AWS_SESSION_TOKEN"
                .to_string(),
        ),
        AwsErrorKind::InvalidSignature => Some(
            "Hint: verify AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY, system clock synchronization, and AWS region"
                .to_string(),
        ),
        AwsErrorKind::RegionMismatch {
            expected_region: Some(reg),
        } => Some(format!(
            "Hint: target resource resides in region '{reg}' (append '?region={reg}' or update AwsConfig.region)"
        )),
        AwsErrorKind::Throttling => Some(
            "Hint: AWS rate limit reached; retry with adaptive backoff or lower transfer concurrency"
                .to_string(),
        ),
        _ => None,
    }
}

fn extract_xml_tag_raw<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)?;
    let after = &xml[s + open.len()..];
    let e = after.find(&close)?;
    Some(&after[..e])
}

fn extract_xml_tag_unescaped(xml: &str, tag: &str) -> Option<String> {
    extract_xml_tag_raw(xml, tag).map(unescape_xml_entities)
}

pub(crate) fn unescape_xml_entities(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}
