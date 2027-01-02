//! Full AWS IAM Identity Center (SSO) & STS Role Assumption engine:
//! - Cached SSO token discovery & proactive refresh (`~/.aws/sso/cache/*.json`, `refresh_token`)
//! - OIDC Authorization Code + RFC 7636 PKCE (`S256`) + Local Loopback `127.0.0.1` HTTP Redirect (`SsoPkceLoginFlow`)
//! - Headless OIDC Device Authorization Flow (`SsoDeviceAuthorization`, `sso_start_device_authorization`, `sso_poll_device_token`)
//! - SSO Portal account/role discovery & federation (`sso_list_accounts`, `sso_list_account_roles`, `sso_get_role_credentials`)
//! - SigV4-authenticated STS `AssumeRole` (`sts_assume_role`).

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::aws::credentials::{
    AwsCredentialSource, AwsCredentials, parse_rfc3339_to_ns, parse_sts_xml_credentials,
};
use crate::aws::error::AwsApiError;
use crate::aws::s3::aws_http_session;
use crate::aws::{Arl, AwsConfig, AwsService, global_aws_context};
use crate::error::{Error, Result};
use crate::http::{BaseHttpSession, HttpMethod, HttpRequest};
use crate::iceberg::monotonic_now_ns;
use crate::uri::{HttpUri, parse_query_pairs, percent_encode_component};

/// Cached AWS IAM Identity Center OIDC token compatible with `~/.aws/sso/cache/*.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoCachedToken {
    pub start_url: String,
    pub region: String,
    pub access_token: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sso_session: Option<String>,
}

impl SsoCachedToken {
    /// Parses `expiresAt` into 64-bit UTC nanoseconds (supporting both ISO-8601 `...Z` and legacy AWS CLI `...UTC`).
    pub fn expiration_ns(&self) -> Option<i64> {
        parse_sso_timestamp_to_ns(&self.expires_at)
    }

    /// Returns `true` if this token is strictly unexpired beyond `now_ns + skew_ns`.
    pub fn is_fresh_at(&self, now_ns: i64, skew_ns: i64) -> bool {
        self.expiration_ns()
            .is_some_and(|exp| exp > now_ns.saturating_add(skew_ns.max(0)))
    }
}

/// Summary of an AWS account assigned in AWS IAM Identity Center.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoAccountInfo {
    pub account_id: String,
    #[serde(default)]
    pub account_name: Option<String>,
    #[serde(default)]
    pub email_address: Option<String>,
}

/// Summary of an IAM Identity Center permission-set role available inside an AWS account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoRoleInfo {
    pub role_name: String,
    pub account_id: String,
}

/// Headless OIDC Device Authorization session returned by [`sso_start_device_authorization`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoDeviceAuthorization {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in_secs: u64,
    pub interval_secs: u64,
    pub start_url: String,
    pub sso_region: String,
}

/// Interactive OIDC Authorization Code + RFC 7636 PKCE (`S256`) login flow bound to a local
/// loopback `127.0.0.1:<ephemeral>/oauth/callback` HTTP listener.
pub struct SsoPkceLoginFlow {
    config: AwsConfig,
    start_url: String,
    sso_region: String,
    sso_session: Option<String>,
    listener: TcpListener,
    local_port: u16,
    redirect_uri: String,
    client_id: String,
    client_secret: Option<String>,
    registration_expires_at: Option<String>,
    code_verifier: String,
    code_challenge: String,
    state: String,
    authorize_url: String,
}

impl SsoPkceLoginFlow {
    /// Binds an ephemeral local loopback listener (`127.0.0.1:0`), registers a public OIDC PKCE
    /// client with `oidc.<sso_region>.amazonaws.com/client/register`, and generates the browser
    /// `authorize_url`.
    pub async fn start(
        config: &AwsConfig,
        start_url: &str,
        sso_region: &str,
        sso_session: Option<&str>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let local_port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{local_port}/oauth/callback");

        let oidc_base = sso_oidc_base_endpoint(config, sso_region);
        let reg_body = json!({
            "clientName": "yggdryl-cli",
            "clientType": "public",
            "grantTypes": ["authorization_code", "refresh_token"],
            "redirectUris": [redirect_uri],
            "issuerUrl": start_url,
            "scopes": ["sso:account:access"]
        });

        let reg_json = post_oidc_json(&format!("{oidc_base}/client/register"), &reg_body).await?;
        let client_id = reg_json
            .get("clientId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Error::Network("AWS SSO OIDC RegisterClient response missing clientId".to_string())
            })?
            .to_string();
        let client_secret = reg_json
            .get("clientSecret")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let registration_expires_at = reg_json
            .get("clientSecretExpiresAt")
            .and_then(|v| v.as_i64())
            .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0))
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string());

        let code_verifier = generate_pkce_code_verifier();
        let code_challenge = pkce_code_challenge_s256(&code_verifier);
        let state = uuid::Uuid::new_v4().simple().to_string();

        let authorize_url = format!(
            "{oidc_base}/authorize?response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge_method=S256&code_challenge={}&scopes={}",
            percent_encode_component(&client_id),
            percent_encode_component(&redirect_uri),
            percent_encode_component(&state),
            percent_encode_component(&code_challenge),
            percent_encode_component("sso:account:access"),
        );

        Ok(Self {
            config: config.clone(),
            start_url: start_url.to_string(),
            sso_region: sso_region.to_string(),
            sso_session: sso_session.map(ToString::to_string),
            listener,
            local_port,
            redirect_uri,
            client_id,
            client_secret,
            registration_expires_at,
            code_verifier,
            code_challenge,
            state,
            authorize_url,
        })
    }

    /// Full browser/UI authorization URL (`https://oidc.<region>.amazonaws.com/authorize?...`).
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// Local loopback redirect URI (`http://127.0.0.1:<port>/oauth/callback`).
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Bound ephemeral TCP port on `127.0.0.1`.
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    /// Expected CSRF `state` token verified on callback.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// RFC 7636 PKCE `code_verifier`.
    pub fn code_verifier(&self) -> &str {
        &self.code_verifier
    }

    /// RFC 7636 PKCE `S256` `code_challenge`.
    pub fn code_challenge(&self) -> &str {
        &self.code_challenge
    }

    /// Registered OIDC `clientId`.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Awaits the incoming `GET /oauth/callback?code=...&state=...` redirect on `127.0.0.1`,
    /// serves a styled HTML confirmation page, exchanges `code` + `code_verifier` at `POST /token`,
    /// and writes the resulting [`SsoCachedToken`] to `~/.aws/sso/cache/`.
    pub async fn wait_for_callback_and_exchange(self, timeout: Duration) -> Result<SsoCachedToken> {
        let (mut sock, _) = tokio::time::timeout(timeout, self.listener.accept())
            .await
            .map_err(|_| {
                Error::Network(format!(
                    "timed out after {}s waiting for AWS SSO browser callback on {}",
                    timeout.as_secs(),
                    self.redirect_uri
                ))
            })??;

        let mut buf = [0u8; 8192];
        let n = sock.read(&mut buf).await?;
        let req_str = String::from_utf8_lossy(&buf[..n]);
        let first_line = req_str.lines().next().unwrap_or("");
        let raw_target = first_line.split_whitespace().nth(1).unwrap_or("/");
        let query_str = raw_target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let pairs = parse_query_pairs(query_str)?;

        let find_q = |k: &str| -> Option<String> {
            pairs
                .iter()
                .find(|(ek, _)| ek == k)
                .map(|(_, ev)| ev.clone())
        };

        if let Some(err_code) = find_q("error") {
            let desc = find_q("error_description").unwrap_or_default();
            let err_html = build_sso_html_page(
                false,
                &format!("AWS SSO Authorization Denied ({err_code}): {desc}"),
            );
            let _ = write_http_html_response(&mut sock, "400 Bad Request", &err_html).await;
            return Err(Error::Config(format!(
                "AWS SSO OAuth callback returned error '{err_code}': {desc}"
            )));
        }

        let got_state = find_q("state").unwrap_or_default();
        if got_state != self.state {
            let err_html = build_sso_html_page(false, "CSRF state mismatch on OAuth callback.");
            let _ = write_http_html_response(&mut sock, "400 Bad Request", &err_html).await;
            return Err(Error::Config(
                "AWS SSO OAuth callback CSRF state mismatch".to_string(),
            ));
        }

        let code = match find_q("code").filter(|c| !c.trim().is_empty()) {
            Some(c) => c,
            None => {
                let err_html = build_sso_html_page(false, "Missing authorization code.");
                let _ = write_http_html_response(&mut sock, "400 Bad Request", &err_html).await;
                return Err(Error::Config(
                    "AWS SSO OAuth callback missing 'code' query parameter".to_string(),
                ));
            }
        };

        let ok_html = build_sso_html_page(
            true,
            "Yggdryl AWS SSO Authenticated — you may close this tab",
        );
        let _ = write_http_html_response(&mut sock, "200 OK", &ok_html).await;
        drop(sock);

        let oidc_base = sso_oidc_base_endpoint(&self.config, &self.sso_region);
        let mut token_req = json!({
            "clientId": self.client_id,
            "grantType": "authorization_code",
            "code": code,
            "redirectUri": self.redirect_uri,
            "codeVerifier": self.code_verifier
        });
        if let Some(ref secret) = self.client_secret {
            token_req["clientSecret"] = Value::String(secret.clone());
        }

        let tok_json = post_oidc_json(&format!("{oidc_base}/token"), &token_req).await?;
        let token = build_cached_token_from_oidc_response(
            &tok_json,
            &self.start_url,
            &self.sso_region,
            Some(self.client_id),
            self.client_secret,
            self.registration_expires_at,
            self.sso_session,
        )?;
        save_sso_cached_token(&self.config, &token, None)?;
        Ok(token)
    }
}

/// Computes the RFC 7636 PKCE `S256` `code_challenge` (`BASE64URL-ENCODE(SHA256(ASCII(code_verifier)))`).
pub fn pkce_code_challenge_s256(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    base64url_encode_no_pad(&digest)
}

fn generate_pkce_code_verifier() -> String {
    let mut entropy = [0u8; 32];
    entropy[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    entropy[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64url_encode_no_pad(&entropy)
}

// =============================================================================
// Headless OIDC Device Authorization Flow
// =============================================================================

/// Initiates an OIDC Device Authorization Flow (`POST /client/register` + `POST /device_authorization`)
/// for headless SSH / CloudShell sessions where a local browser loopback redirect is unreachable.
pub async fn sso_start_device_authorization(
    config: &AwsConfig,
    start_url: &str,
    sso_region: &str,
) -> Result<SsoDeviceAuthorization> {
    let oidc_base = sso_oidc_base_endpoint(config, sso_region);
    let reg_body = json!({
        "clientName": "yggdryl-cli",
        "clientType": "public",
        "scopes": ["sso:account:access"]
    });
    let reg_json = post_oidc_json(&format!("{oidc_base}/client/register"), &reg_body).await?;
    let client_id = reg_json
        .get("clientId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Network("OIDC RegisterClient missing clientId".to_string()))?
        .to_string();
    let client_secret = reg_json
        .get("clientSecret")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let mut dev_req = json!({
        "clientId": client_id,
        "startUrl": start_url
    });
    if let Some(ref secret) = client_secret {
        dev_req["clientSecret"] = Value::String(secret.clone());
    }
    let dev_json = post_oidc_json(&format!("{oidc_base}/device_authorization"), &dev_req).await?;

    let device_code = dev_json
        .get("deviceCode")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::Network("OIDC StartDeviceAuthorization missing deviceCode".to_string()))?
        .to_string();
    let user_code = dev_json
        .get("userCode")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let verification_uri = dev_json
        .get("verificationUri")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let verification_uri_complete = dev_json
        .get("verificationUriComplete")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let expires_in_secs = dev_json
        .get("expiresIn")
        .and_then(|v| v.as_u64())
        .unwrap_or(600);
    let interval_secs = dev_json
        .get("interval")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .max(1);

    Ok(SsoDeviceAuthorization {
        client_id,
        client_secret,
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in_secs,
        interval_secs,
        start_url: start_url.to_string(),
        sso_region: sso_region.to_string(),
    })
}

/// Polls `POST /token` (`urn:ietf:params:oauth:grant-type:device_code`) until the user approves
/// the device code or `max_wait` elapses, persisting the resulting [`SsoCachedToken`].
pub async fn sso_poll_device_token(
    config: &AwsConfig,
    auth: &SsoDeviceAuthorization,
    sso_session: Option<&str>,
    max_wait: Duration,
) -> Result<SsoCachedToken> {
    let oidc_base = sso_oidc_base_endpoint(config, &auth.sso_region);
    let token_url = format!("{oidc_base}/token");
    let deadline = tokio::time::Instant::now() + max_wait;
    let mut poll_interval = Duration::from_secs(auth.interval_secs.max(1));

    loop {
        let mut req_body = json!({
            "clientId": auth.client_id,
            "grantType": "urn:ietf:params:oauth:grant-type:device_code",
            "deviceCode": auth.device_code
        });
        if let Some(ref secret) = auth.client_secret {
            req_body["clientSecret"] = Value::String(secret.clone());
        }

        let target = HttpUri::parse(&token_url)?;
        let payload = Bytes::from(serde_json::to_vec(&req_body)?);
        let req = HttpRequest::new(HttpMethod::Post, target)?
            .with_bytes(payload)
            .with_header("content-type", "application/json")
            .with_header("accept", "application/json")
            .with_follow_redirects(false);
        let resp = aws_http_session().send(req).await?;

        if resp.is_success() {
            let tok_json: Value = resp.json()?;
            let token = build_cached_token_from_oidc_response(
                &tok_json,
                &auth.start_url,
                &auth.sso_region,
                Some(auth.client_id.clone()),
                auth.client_secret.clone(),
                None,
                sso_session.map(ToString::to_string),
            )?;
            save_sso_cached_token(config, &token, None)?;
            return Ok(token);
        }

        let api_err = AwsApiError::from_http_response("sso-oidc", &resp);
        let code_lower = api_err.code.to_ascii_lowercase();
        if code_lower == "authorization_pending" || code_lower == "authorizationpendingexception" {
            // Keep polling
        } else if code_lower == "slow_down" || code_lower == "slowdownexception" {
            poll_interval += Duration::from_secs(5);
        } else {
            return Err(api_err.to_error());
        }

        if tokio::time::Instant::now() + poll_interval >= deadline {
            return Err(Error::Network(
                "timed out waiting for AWS SSO device authorization approval".to_string(),
            ));
        }
        tokio::time::sleep(poll_interval).await;
    }
}

// =============================================================================
// Cached SSO Token Discovery & Proactive `refresh_token` Renewal
// =============================================================================

/// Scans `~/.aws/sso/cache/*.json` (or `config.resolved_sso_cache_dir()`) for a token matching
/// `start_url` or `sso_session`. If expired (or within `config.refresh_skew_ns`) and `refreshToken`
/// and `clientId` exist, refreshes it via `POST /token` (`grantType: "refresh_token"`) and persists
/// the updated JSON back to disk!
pub async fn load_or_refresh_sso_token(
    config: &AwsConfig,
    start_url: Option<&str>,
    sso_region: &str,
    sso_session: Option<&str>,
) -> Result<Option<SsoCachedToken>> {
    let Some(cache_dir) = config.resolved_sso_cache_dir() else {
        return Ok(None);
    };
    let Some((file_path, best_tok)) =
        find_matching_sso_cached_token(&cache_dir, start_url, sso_session)
    else {
        return Ok(None);
    };

    let now_ns = monotonic_now_ns();
    let skew_ns = config.refresh_skew_ns.max(0);
    if best_tok.is_fresh_at(now_ns, skew_ns) {
        return Ok(Some(best_tok));
    }

    // Attempt automatic OIDC refresh_token exchange if refresh material is available
    if let (Some(refresh_tok), Some(client_id)) = (
        best_tok
            .refresh_token
            .as_deref()
            .filter(|s| !s.trim().is_empty()),
        best_tok
            .client_id
            .as_deref()
            .filter(|s| !s.trim().is_empty()),
    ) {
        let eff_region = if !sso_region.trim().is_empty() {
            sso_region
        } else {
            &best_tok.region
        };
        match sso_oidc_refresh_token(
            config,
            eff_region,
            client_id,
            best_tok.client_secret.as_deref(),
            refresh_tok,
        )
        .await
        {
            Ok(tok_json) => {
                let mut refreshed = build_cached_token_from_oidc_response(
                    &tok_json,
                    &best_tok.start_url,
                    eff_region,
                    Some(client_id.to_string()),
                    best_tok.client_secret.clone(),
                    best_tok.registration_expires_at.clone(),
                    best_tok
                        .sso_session
                        .clone()
                        .or_else(|| sso_session.map(ToString::to_string)),
                )?;
                if refreshed.refresh_token.is_none() {
                    refreshed.refresh_token = Some(refresh_tok.to_string());
                }
                save_sso_cached_token(config, &refreshed, Some(&file_path))?;
                return Ok(Some(refreshed));
            }
            Err(refresh_err) => {
                // If the token hasn't hard-expired yet (only inside skew window), keep using it
                if best_tok.is_fresh_at(now_ns, 0) {
                    return Ok(Some(best_tok));
                }
                return Err(refresh_err);
            }
        }
    }

    if best_tok.is_fresh_at(now_ns, 0) {
        return Ok(Some(best_tok));
    }

    Err(Error::Config(
        "AWS SSO cached access token has expired and has no refreshToken — Hint: credentials expired; refresh via 'yggdryl aws sso login' or check AWS_SESSION_TOKEN"
            .to_string(),
    ))
}

/// Synchronous fast check for an already-fresh SSO token in `~/.aws/sso/cache/*.json` (without network I/O).
pub fn find_fresh_sso_cached_token_sync(
    config: &AwsConfig,
    start_url: Option<&str>,
    sso_session: Option<&str>,
) -> Option<SsoCachedToken> {
    let cache_dir = config.resolved_sso_cache_dir()?;
    let (_, tok) = find_matching_sso_cached_token(&cache_dir, start_url, sso_session)?;
    if tok.is_fresh_at(monotonic_now_ns(), config.refresh_skew_ns.max(0)) {
        Some(tok)
    } else {
        None
    }
}

///Persists `token` into `~/.aws/sso/cache/` using optimistic error-driven directory creation.
pub fn save_sso_cached_token(
    config: &AwsConfig,
    token: &SsoCachedToken,
    existing_path: Option<&Path>,
) -> Result<PathBuf> {
    let cache_dir = config.resolved_sso_cache_dir().ok_or_else(|| {
        Error::Config("cannot determine ~/.aws/sso/cache directory".to_string())
    })?;
    let target_path = match existing_path {
        Some(p) => p.to_path_buf(),
        None => {
            let key_seed = token
                .sso_session
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&token.start_url);
            let digest = hex::encode(Sha256::digest(key_seed.trim().as_bytes()));
            cache_dir.join(format!("{}.json", &digest[..40]))
        }
    };

    let bytes = serde_json::to_vec_pretty(token)?;
    match std::fs::write(&target_path, &bytes) {
        Ok(()) => Ok(target_path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&cache_dir)?;
            std::fs::write(&target_path, &bytes)?;
            Ok(target_path)
        }
        Err(e) => Err(Error::Io(e)),
    }
}

async fn sso_oidc_refresh_token(
    config: &AwsConfig,
    sso_region: &str,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<Value> {
    let oidc_base = sso_oidc_base_endpoint(config, sso_region);
    let mut body = json!({
        "clientId": client_id,
        "grantType": "refresh_token",
        "refreshToken": refresh_token
    });
    if let Some(secret) = client_secret.filter(|s| !s.trim().is_empty()) {
        body["clientSecret"] = Value::String(secret.to_string());
    }
    post_oidc_json(&format!("{oidc_base}/token"), &body).await
}

fn find_matching_sso_cached_token(
    cache_dir: &Path,
    start_url: Option<&str>,
    sso_session: Option<&str>,
) -> Option<(PathBuf, SsoCachedToken)> {
    let entries = std::fs::read_dir(cache_dir).ok()?;
    let norm_start = start_url
        .map(|s| s.trim().trim_end_matches('/').to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let norm_sess = sso_session
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut best: Option<(i64, PathBuf, SsoCachedToken)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(tok) = serde_json::from_str::<SsoCachedToken>(&raw) else {
            continue;
        };
        if tok.access_token.trim().is_empty() {
            continue;
        }

        let tok_start = tok.start_url.trim().trim_end_matches('/').to_ascii_lowercase();
        let tok_sess = tok
            .sso_session
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());
        let stem_lower = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());

        let matches_start = norm_start.as_ref().is_some_and(|ns| &tok_start == ns);
        let matches_sess = norm_sess.as_ref().is_some_and(|ns| {
            tok_sess.as_deref() == Some(ns.as_str()) || stem_lower.as_deref() == Some(ns.as_str())
        });

        let matched = if norm_start.is_some() || norm_sess.is_some() {
            matches_start || matches_sess
        } else {
            !tok_start.is_empty()
        };

        if matched {
            let exp_ns = tok.expiration_ns().unwrap_or(0);
            if best.as_ref().is_none_or(|(best_exp, _, _)| exp_ns >= *best_exp) {
                best = Some((exp_ns, path, tok));
            }
        }
    }

    best.map(|(_, p, t)| (p, t))
}

// =============================================================================
// SSO Portal Federation & Account / Role Discovery
// =============================================================================

/// Lists AWS accounts assigned to the authenticated SSO user (`GET /assignment/accounts`).
pub async fn sso_list_accounts(
    sso_region: &str,
    access_token: &str,
) -> Result<Vec<SsoAccountInfo>> {
    let cfg = global_aws_context().config();
    sso_list_accounts_with_config(&cfg, sso_region, access_token).await
}

/// Lists AWS accounts assigned to the authenticated SSO user using explicit `config` endpoint overrides.
pub async fn sso_list_accounts_with_config(
    config: &AwsConfig,
    sso_region: &str,
    access_token: &str,
) -> Result<Vec<SsoAccountInfo>> {
    let portal_base = sso_portal_base_endpoint(config, sso_region);
    let mut accounts = Vec::new();
    let mut next_token: Option<String> = None;

    loop {
        let url = match &next_token {
            Some(nt) => format!(
                "{portal_base}/assignment/accounts?next_token={}",
                percent_encode_component(nt)
            ),
            None => format!("{portal_base}/assignment/accounts"),
        };
        let val = get_sso_portal_json(&url, access_token).await?;
        if let Some(arr) = val.get("accountList").and_then(|v| v.as_array()) {
            for item in arr {
                if let Ok(acct) = serde_json::from_value::<SsoAccountInfo>(item.clone()) {
                    accounts.push(acct);
                }
            }
        }
        next_token = val
            .get("nextToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if next_token.is_none() {
            break;
        }
    }
    Ok(accounts)
}

/// Lists IAM Identity Center permission-set roles available in `account_id` (`GET /assignment/roles`).
pub async fn sso_list_account_roles(
    sso_region: &str,
    access_token: &str,
    account_id: &str,
) -> Result<Vec<SsoRoleInfo>> {
    let cfg = global_aws_context().config();
    sso_list_account_roles_with_config(&cfg, sso_region, access_token, account_id).await
}

/// Lists IAM Identity Center roles in `account_id` using explicit `config` endpoint overrides.
pub async fn sso_list_account_roles_with_config(
    config: &AwsConfig,
    sso_region: &str,
    access_token: &str,
    account_id: &str,
) -> Result<Vec<SsoRoleInfo>> {
    let portal_base = sso_portal_base_endpoint(config, sso_region);
    let mut roles = Vec::new();
    let mut next_token: Option<String> = None;

    loop {
        let mut url = format!(
            "{portal_base}/assignment/roles?account_id={}",
            percent_encode_component(account_id)
        );
        if let Some(ref nt) = next_token {
            url.push_str(&format!("&next_token={}", percent_encode_component(nt)));
        }
        let val = get_sso_portal_json(&url, access_token).await?;
        if let Some(arr) = val.get("roleList").and_then(|v| v.as_array()) {
            for item in arr {
                if let Ok(role) = serde_json::from_value::<SsoRoleInfo>(item.clone()) {
                    roles.push(role);
                }
            }
        }
        next_token = val
            .get("nextToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if next_token.is_none() {
            break;
        }
    }
    Ok(roles)
}

/// Exchanges an SSO OIDC `access_token` for temporary STS role credentials via
/// `GET https://portal.sso.<sso_region>.amazonaws.com/federation/credentials?account_id=...&role_name=...`
/// (`x-amz-sso_bearer_token`), returning [`AwsCredentials`] with exact 64-bit nanosecond `expiration_ns`.
pub async fn sso_get_role_credentials(
    sso_region: &str,
    access_token: &str,
    account_id: &str,
    role_name: &str,
) -> Result<AwsCredentials> {
    let cfg = global_aws_context().config();
    let profile_name = cfg.effective_profile().to_string();
    sso_get_role_credentials_with_config(
        &cfg,
        &profile_name,
        sso_region,
        access_token,
        account_id,
        role_name,
    )
    .await
}

/// Exchanges an SSO OIDC `access_token` for temporary role credentials with explicit `AwsConfig` and `profile_name`.
pub async fn sso_get_role_credentials_with_config(
    config: &AwsConfig,
    profile_name: &str,
    sso_region: &str,
    access_token: &str,
    account_id: &str,
    role_name: &str,
) -> Result<AwsCredentials> {
    let portal_base = sso_portal_base_endpoint(config, sso_region);
    let url = format!(
        "{portal_base}/federation/credentials?account_id={}&role_name={}",
        percent_encode_component(account_id),
        percent_encode_component(role_name),
    );
    let val = get_sso_portal_json(&url, access_token).await?;
    let rc = val.get("roleCredentials").ok_or_else(|| {
        Error::Network(format!(
            "AWS SSO GetRoleCredentials missing roleCredentials object: {val}"
        ))
    })?;

    let ak = rc
        .get("accessKeyId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Network("SSO roleCredentials missing accessKeyId".to_string()))?;
    let sk = rc
        .get("secretAccessKey")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Network("SSO roleCredentials missing secretAccessKey".to_string()))?;
    let session_token = rc
        .get("sessionToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let expiration_ns = rc
        .get("expiration")
        .and_then(|v| v.as_i64())
        .map(|exp_ms| exp_ms.saturating_mul(1_000_000));

    Ok(AwsCredentials::new(
        ak,
        sk,
        session_token,
        expiration_ns,
        config.region.clone(),
        AwsCredentialSource::SsoProfile(profile_name.to_string()),
        config,
    ))
}

// =============================================================================
// SigV4-Signed AWS STS `AssumeRole`
// =============================================================================

/// Executes a SigV4-signed `POST` `Action=AssumeRole&Version=2011-06-15` against AWS STS using
/// `base_creds`, returning temporary [`AwsCredentials`] tagged with [`AwsCredentialSource::AssumedRole`]
/// and exact 64-bit nanosecond `expiration_ns`.
pub async fn sts_assume_role(
    config: &AwsConfig,
    base_creds: &AwsCredentials,
    role_arn: &str,
    role_session_name: Option<&str>,
    external_id: Option<&str>,
    duration_secs: Option<u32>,
) -> Result<AwsCredentials> {
    let region = if !config.region.trim().is_empty() {
        config.region.clone()
    } else {
        base_creds.region.clone()
    };
    let sts_ep = config
        .endpoint_for(&AwsService::Sts)
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| format!("https://sts.{region}.amazonaws.com"));

    let base_http = HttpUri::parse(&sts_ep)?;
    let mut raw = base_http.as_raw().clone();
    if raw.path.is_empty() {
        raw.path = "/".to_string();
    }
    raw.query.clear();
    let arl = Arl::from_raw_service(raw, "sts", Some(&region))?;
    let target_uri = arl.to_http_uri()?;

    let sess_name = role_session_name
        .filter(|s| !s.trim().is_empty())
        .or(config.role_session_name.as_deref())
        .unwrap_or("yggdryl-assumed-session");

    let mut form = vec![
        format!("Action={}", percent_encode_component("AssumeRole")),
        format!("Version={}", percent_encode_component("2011-06-15")),
        format!("RoleArn={}", percent_encode_component(role_arn)),
        format!("RoleSessionName={}", percent_encode_component(sess_name)),
    ];
    if let Some(ext) = external_id
        .filter(|s| !s.trim().is_empty())
        .or(config.external_id.as_deref())
    {
        form.push(format!("ExternalId={}", percent_encode_component(ext)));
    }
    if let Some(dur) = duration_secs {
        form.push(format!("DurationSeconds={dur}"));
    }

    let payload = Bytes::from(form.join("&").into_bytes());
    let extra_hdrs: &[(&str, &str)] = &[("content-type", "application/x-www-form-urlencoded")];

    let signer = base_creds.to_sigv4(Some(&region));
    let signed = signer.sign_uri("sts", "POST", &arl, &payload, Utc::now(), extra_hdrs)?;

    let mut req = HttpRequest::new(HttpMethod::Post, target_uri)?
        .with_bytes(payload)
        .with_follow_redirects(false)
        .with_auto_decompress(true);
    for (k, v) in extra_hdrs {
        req = req.with_header(*k, *v);
    }
    for (k, v) in signed {
        if k != "host" {
            req = req.with_header(k, v);
        }
    }

    let resp = aws_http_session().send(req).await?;
    if !resp.is_success() {
        return Err(AwsApiError::from_http_response("sts", &resp).to_error());
    }

    let xml = resp.text()?;
    parse_sts_xml_credentials(
        &xml,
        AwsCredentialSource::AssumedRole(role_arn.to_string()),
        config,
    )?
    .ok_or_else(|| {
        Error::Network(format!(
            "STS AssumeRole response missing <Credentials> for '{role_arn}': {}",
            xml.trim()
        ))
    })
}

// =============================================================================
// Internal OIDC / SSO Portal Helpers
// =============================================================================

fn sso_oidc_base_endpoint(config: &AwsConfig, sso_region: &str) -> String {
    if let Some(ep) = config.endpoint_for(&AwsService::SsoOidc) {
        return ep.trim_end_matches('/').to_string();
    }
    format!("https://oidc.{sso_region}.amazonaws.com")
}

fn sso_portal_base_endpoint(config: &AwsConfig, sso_region: &str) -> String {
    if let Some(ep) = config.endpoint_for(&AwsService::Sso) {
        return ep.trim_end_matches('/').to_string();
    }
    format!("https://portal.sso.{sso_region}.amazonaws.com")
}

async fn post_oidc_json(url: &str, body: &Value) -> Result<Value> {
    let target = HttpUri::parse(url)?;
    let payload = Bytes::from(serde_json::to_vec(body)?);
    let req = HttpRequest::new(HttpMethod::Post, target)?
        .with_bytes(payload)
        .with_header("content-type", "application/json")
        .with_header("accept", "application/json")
        .with_follow_redirects(false);
    let resp = aws_http_session().send(req).await?;
    if !resp.is_success() {
        return Err(AwsApiError::from_http_response("sso-oidc", &resp).to_error());
    }
    resp.json()
}

async fn get_sso_portal_json(url: &str, access_token: &str) -> Result<Value> {
    let target = HttpUri::parse(url)?;
    let req = HttpRequest::new(HttpMethod::Get, target)?
        .with_header("x-amz-sso_bearer_token", access_token.trim())
        .with_header("accept", "application/json")
        .with_follow_redirects(false)
        .with_idempotent(true);
    let resp = aws_http_session().send(req).await?;
    if !resp.is_success() {
        return Err(AwsApiError::from_http_response("sso", &resp).to_error());
    }
    resp.json()
}

fn build_cached_token_from_oidc_response(
    tok_json: &Value,
    start_url: &str,
    sso_region: &str,
    client_id: Option<String>,
    client_secret: Option<String>,
    registration_expires_at: Option<String>,
    sso_session: Option<String>,
) -> Result<SsoCachedToken> {
    let access_token = tok_json
        .get("accessToken")
        .or_else(|| tok_json.get("access_token"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Network("OIDC CreateToken response missing accessToken".to_string()))?
        .to_string();
    let expires_in = tok_json
        .get("expiresIn")
        .or_else(|| tok_json.get("expires_in"))
        .and_then(|v| v.as_i64())
        .unwrap_or(28_800);
    let expires_at = (Utc::now() + chrono::Duration::seconds(expires_in.max(1)))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let refresh_token = tok_json
        .get("refreshToken")
        .or_else(|| tok_json.get("refresh_token"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Ok(SsoCachedToken {
        start_url: start_url.to_string(),
        region: sso_region.to_string(),
        access_token,
        expires_at,
        client_id,
        client_secret,
        registration_expires_at,
        refresh_token,
        sso_session,
    })
}

fn parse_sso_timestamp_to_ns(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Some(ns) = parse_rfc3339_to_ns(trimmed) {
        return Some(ns);
    }
    if let Some(stripped) = trimmed.strip_suffix("UTC") {
        return parse_rfc3339_to_ns(&format!("{}Z", stripped.trim()));
    }
    None
}

fn build_sso_html_page(ok: bool, headline: &str) -> String {
    let color = if ok { "#10b981" } else { "#ef4444" };
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"/><title>Yggdryl AWS SSO</title>\
         <style>body{{font-family:system-ui,-apple-system,sans-serif;background:#0f172a;color:#f8fafc;\
         display:flex;align-items:center;justify-content:center;height:100vh;margin:0}}\
         .card{{background:#1e293b;border:1px solid {color};border-radius:12px;padding:32px 40px;\
         box-shadow:0 20px 40px rgba(0,0,0,0.4);text-align:center;max-width:520px}}\
         h1{{font-size:1.25rem;color:{color};margin:0 0 8px 0}}p{{color:#94a3b8;margin:0;font-size:0.95rem}}</style>\
         </head><body><div class=\"card\"><h1>{headline}</h1>\
         <p>Return to your Yggdryl terminal or dashboard.</p></div></body></html>"
    )
}

async fn write_http_html_response(
    sock: &mut tokio::net::TcpStream,
    status_line: &str,
    html: &str,
) -> io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{html}",
        html.len()
    );
    sock.write_all(resp.as_bytes()).await?;
    sock.flush().await
}

fn base64url_encode_no_pad(input: &[u8]) -> String {
    const URL_SAFE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(URL_SAFE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(URL_SAFE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(URL_SAFE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(URL_SAFE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}
