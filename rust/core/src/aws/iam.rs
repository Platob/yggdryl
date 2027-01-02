//! Full AWS Identity and Access Management (`IamClient`, `AwsService::Iam`, signing `"iam"`,
//! global region `"us-east-1"`, `https://iam.amazonaws.com`) supporting Users, Roles,
//! Inline & Managed Policies CRUD, Least-Privilege Policy Synthesis (with mandatory `NothingPublic`
//! explicit `Deny`), and Non-Destructive Auto-Configuration (`preview_or_apply_yggdryl_user_permissions`).

use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::aws::credentials::parse_rfc3339_to_ns;
use crate::aws::error::{AwsApiError, unescape_xml_entities};
use crate::aws::s3::aws_http_session;
use crate::aws::{Arl, AwsContext, AwsService};
use crate::error::{Error, Result};
use crate::http::{BaseHttpSession, HttpMethod, HttpRequest};
use crate::uri::{HttpUri, percent_decode, percent_encode_component};

/// AWS IAM Query API version (`2010-05-08`).
pub const AWS_IAM_API_VERSION: &str = "2010-05-08";

/// Global AWS IAM SigV4 signing region (`us-east-1`).
pub const AWS_IAM_SIGNING_REGION: &str = "us-east-1";

/// Default inline policy name managed by Yggdryl auto-permissions.
pub const DEFAULT_YGGDRYL_INLINE_POLICY_NAME: &str = "YggdrylLeastPrivilegePolicy";

/// Metadata describing an AWS IAM User.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamUser {
    pub user_id: String,
    pub user_name: String,
    pub arn: String,
    pub path: String,
    pub create_date: Option<String>,
    pub create_date_ns: Option<i64>,
}

/// Metadata describing an AWS IAM Access Key (without secret key material).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamAccessKeyMetadata {
    pub user_name: String,
    pub access_key_id: String,
    pub status: String,
    pub create_date: Option<String>,
    pub create_date_ns: Option<i64>,
}

/// Metadata describing an AWS IAM Role (including decoded trust policy JSON when returned).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamRole {
    pub role_id: String,
    pub role_name: String,
    pub arn: String,
    pub path: String,
    pub description: Option<String>,
    pub assume_role_policy_document: Option<Value>,
    pub max_session_duration_secs: Option<u64>,
    pub create_date: Option<String>,
    pub create_date_ns: Option<i64>,
}

/// Summary of a managed IAM policy attached to a user or role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamAttachedPolicy {
    pub policy_name: String,
    pub policy_arn: String,
}

/// Metadata describing a customer-managed or AWS-managed IAM policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamManagedPolicy {
    pub policy_name: String,
    pub policy_id: String,
    pub arn: String,
    pub path: String,
    pub default_version_id: Option<String>,
    pub attachment_count: Option<u64>,
    pub description: Option<String>,
    pub create_date: Option<String>,
    pub create_date_ns: Option<i64>,
}

/// Diff & audit report returned by [`IamClient::preview_or_apply_yggdryl_user_permissions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamPermissionEnsureReport {
    pub user_name: String,
    pub policy_name: String,
    pub account_id: String,
    pub applied: bool,
    pub had_existing_policy: bool,
    pub preserved_deny_statement_count: usize,
    pub added_actions: Vec<String>,
    pub existing_policy: Option<Value>,
    pub merged_policy: Value,
}

/// SigV4-authenticated AWS IAM Query protocol client (`POST /`, `Version=2010-05-08`, signed in `us-east-1`).
#[derive(Clone)]
pub struct IamClient {
    ctx: Arc<AwsContext>,
}

impl IamClient {
    /// Creates an `IamClient` sharing centralized `ctx`.
    pub fn new(ctx: Arc<AwsContext>) -> Self {
        Self { ctx }
    }

    /// Creates an `IamClient` bound to `global_aws_context()`.
    pub fn from_global() -> Self {
        Self::new(crate::aws::global_aws_context())
    }

    /// Underlying centralized `AwsContext`.
    pub fn aws_context(&self) -> &Arc<AwsContext> {
        &self.ctx
    }

    /// Base IAM HTTPS endpoint (honoring `AwsConfig::endpoint_for(&AwsService::Iam)` for mock testing).
    pub fn base_endpoint(&self) -> String {
        let cfg = self.ctx.config();
        if let Some(ep) = cfg.endpoint_for(&AwsService::Iam) {
            return ep.trim_end_matches('/').to_string();
        }
        "https://iam.amazonaws.com".to_string()
    }

    /// Executes a signed AWS IAM Query call (`Action=<action>&Version=2010-05-08&...`) and returns the XML payload.
    pub async fn query_call(&self, action: &str, params: &[(&str, &str)]) -> Result<String> {
        let base = HttpUri::parse(&self.base_endpoint())?;
        let mut raw = base.as_raw().clone();
        if raw.path.is_empty() {
            raw.path = "/".to_string();
        }
        raw.query.clear();

        let arl = Arl::from_raw_service(raw, "iam", Some(AWS_IAM_SIGNING_REGION))?;
        let target_uri = arl.to_http_uri()?;

        let mut form_pairs = Vec::with_capacity(params.len() + 2);
        form_pairs.push(format!("Action={}", percent_encode_component(action)));
        form_pairs.push(format!(
            "Version={}",
            percent_encode_component(AWS_IAM_API_VERSION)
        ));
        for (k, v) in params {
            form_pairs.push(format!(
                "{}={}",
                percent_encode_component(k),
                percent_encode_component(v)
            ));
        }
        let payload = Bytes::from(form_pairs.join("&").into_bytes());
        let extra_hdrs: &[(&str, &str)] =
            &[("content-type", "application/x-www-form-urlencoded")];

        let mut req = HttpRequest::new(HttpMethod::Post, target_uri)?
            .with_bytes(payload.clone())
            .with_follow_redirects(false)
            .with_auto_decompress(true)
            .with_idempotent(action.starts_with("Get") || action.starts_with("List"));
        for (k, v) in extra_hdrs {
            req = req.with_header(*k, *v);
        }

        if let Some(signed_map) = self
            .ctx
            .sign_uri_headers(
                &AwsService::Iam,
                "POST",
                &arl,
                Some(AWS_IAM_SIGNING_REGION),
                &payload,
                extra_hdrs,
            )
            .await?
        {
            for (k, v) in signed_map.iter() {
                if k.as_str() != "host" {
                    if let Ok(vs) = v.to_str() {
                        req = req.with_header(k.as_str(), vs);
                    }
                }
            }
        }

        let resp = aws_http_session().send(req).await?;
        if !resp.is_success() {
            return Err(AwsApiError::from_http_response("iam", &resp).to_error());
        }
        resp.text()
    }

    // =========================================================================
    // Users CRUD
    // =========================================================================

    /// Fetches the IAM user corresponding to the calling access key (`Action=GetUser` without `UserName`).
    pub async fn get_current_user(&self) -> Result<IamUser> {
        let xml = self.query_call("GetUser", &[]).await?;
        parse_iam_user_from_response(&xml)
    }

    /// Creates a new IAM user (`Action=CreateUser`).
    pub async fn create_user(&self, user_name: &str, path: Option<&str>) -> Result<IamUser> {
        let mut params = vec![("UserName", user_name)];
        if let Some(p) = path.filter(|s| !s.trim().is_empty()) {
            params.push(("Path", p));
        }
        let xml = self.query_call("CreateUser", &params).await?;
        parse_iam_user_from_response(&xml)
    }

    /// Fetches a specific IAM user by `user_name` (`Action=GetUser`).
    pub async fn get_user(&self, user_name: &str) -> Result<IamUser> {
        let xml = self
            .query_call("GetUser", &[("UserName", user_name)])
            .await?;
        parse_iam_user_from_response(&xml)
    }

    /// Lists IAM users, optionally filtered by `path_prefix` (`Action=ListUsers`, auto-paginating `Marker`).
    pub async fn list_users(&self, path_prefix: Option<&str>) -> Result<Vec<IamUser>> {
        let mut users = Vec::new();
        let mut marker: Option<String> = None;

        loop {
            let mut params = Vec::new();
            if let Some(p) = path_prefix.filter(|s| !s.trim().is_empty()) {
                params.push(("PathPrefix", p));
            }
            if let Some(ref m) = marker {
                params.push(("Marker", m.as_str()));
            }
            let xml = self.query_call("ListUsers", &params).await?;
            if let Some(users_block) = extract_first_xml_block(&xml, "Users") {
                for member in extract_all_xml_blocks(users_block, "member") {
                    if let Some(u) = parse_iam_user_block(member) {
                        users.push(u);
                    }
                }
            }
            if xml_is_truncated(&xml) {
                marker = extract_xml_text(&xml, "Marker");
                if marker.is_some() {
                    continue;
                }
            }
            break;
        }
        Ok(users)
    }

    /// Renames or moves an IAM user (`Action=UpdateUser`).
    pub async fn update_user(
        &self,
        user_name: &str,
        new_user_name: Option<&str>,
        new_path: Option<&str>,
    ) -> Result<()> {
        let mut params = vec![("UserName", user_name)];
        if let Some(nn) = new_user_name.filter(|s| !s.trim().is_empty()) {
            params.push(("NewUserName", nn));
        }
        if let Some(np) = new_path.filter(|s| !s.trim().is_empty()) {
            params.push(("NewPath", np));
        }
        let _ = self.query_call("UpdateUser", &params).await?;
        Ok(())
    }

    /// Deletes an IAM user (`Action=DeleteUser`), treating missing users (`404` / `NoSuchEntity`) idempotently.
    pub async fn delete_user(&self, user_name: &str) -> Result<()> {
        ignore_not_found(
            self.query_call("DeleteUser", &[("UserName", user_name)])
                .await
                .map(|_| ()),
        )
    }

    /// Lists access key metadata for `user_name` (or calling user if `None`, `Action=ListAccessKeys`).
    pub async fn list_access_keys(
        &self,
        user_name: Option<&str>,
    ) -> Result<Vec<IamAccessKeyMetadata>> {
        let mut params = Vec::new();
        if let Some(u) = user_name.filter(|s| !s.trim().is_empty()) {
            params.push(("UserName", u));
        }
        let xml = self.query_call("ListAccessKeys", &params).await?;
        let mut out = Vec::new();
        let scope = extract_first_xml_block(&xml, "AccessKeyMetadata").unwrap_or(&xml);
        for member in extract_all_xml_blocks(scope, "member") {
            let create_date = extract_xml_text(member, "CreateDate");
            let create_date_ns = create_date.as_deref().and_then(parse_rfc3339_to_ns);
            if let Some(ak) = extract_xml_text(member, "AccessKeyId") {
                out.push(IamAccessKeyMetadata {
                    user_name: extract_xml_text(member, "UserName")
                        .or_else(|| user_name.map(ToString::to_string))
                        .unwrap_or_default(),
                    access_key_id: ak,
                    status: extract_xml_text(member, "Status").unwrap_or_default(),
                    create_date,
                    create_date_ns,
                });
            }
        }
        Ok(out)
    }

    // =========================================================================
    // Roles CRUD
    // =========================================================================

    /// Creates an IAM Role with an assume-role trust policy JSON document (`Action=CreateRole`).
    pub async fn create_role(
        &self,
        role_name: &str,
        assume_role_policy_json: &str,
        description: Option<&str>,
        path: Option<&str>,
    ) -> Result<IamRole> {
        let mut params = vec![
            ("RoleName", role_name),
            ("AssumeRolePolicyDocument", assume_role_policy_json),
        ];
        if let Some(d) = description.filter(|s| !s.trim().is_empty()) {
            params.push(("Description", d));
        }
        if let Some(p) = path.filter(|s| !s.trim().is_empty()) {
            params.push(("Path", p));
        }
        let xml = self.query_call("CreateRole", &params).await?;
        parse_iam_role_from_response(&xml)
    }

    /// Fetches an IAM Role by `role_name` (`Action=GetRole`).
    pub async fn get_role(&self, role_name: &str) -> Result<IamRole> {
        let xml = self
            .query_call("GetRole", &[("RoleName", role_name)])
            .await?;
        parse_iam_role_from_response(&xml)
    }

    /// Lists IAM Roles, optionally filtered by `path_prefix` (`Action=ListRoles`, auto-paginating `Marker`).
    pub async fn list_roles(&self, path_prefix: Option<&str>) -> Result<Vec<IamRole>> {
        let mut roles = Vec::new();
        let mut marker: Option<String> = None;

        loop {
            let mut params = Vec::new();
            if let Some(p) = path_prefix.filter(|s| !s.trim().is_empty()) {
                params.push(("PathPrefix", p));
            }
            if let Some(ref m) = marker {
                params.push(("Marker", m.as_str()));
            }
            let xml = self.query_call("ListRoles", &params).await?;
            if let Some(roles_block) = extract_first_xml_block(&xml, "Roles") {
                for member in extract_all_xml_blocks(roles_block, "member") {
                    if let Some(r) = parse_iam_role_block(member) {
                        roles.push(r);
                    }
                }
            }
            if xml_is_truncated(&xml) {
                marker = extract_xml_text(&xml, "Marker");
                if marker.is_some() {
                    continue;
                }
            }
            break;
        }
        Ok(roles)
    }

    /// Updates an IAM Role's description or maximum session duration (`Action=UpdateRole`).
    pub async fn update_role(
        &self,
        role_name: &str,
        description: Option<&str>,
        max_session_duration_secs: Option<u64>,
    ) -> Result<()> {
        let dur_str = max_session_duration_secs.map(|d| d.to_string());
        let mut params = vec![("RoleName", role_name)];
        if let Some(d) = description {
            params.push(("Description", d));
        }
        if let Some(ref ds) = dur_str {
            params.push(("MaxSessionDuration", ds.as_str()));
        }
        let _ = self.query_call("UpdateRole", &params).await?;
        Ok(())
    }

    /// Updates an IAM Role's assume-role trust policy document (`Action=UpdateAssumeRolePolicy`).
    pub async fn update_assume_role_policy(
        &self,
        role_name: &str,
        policy_json: &str,
    ) -> Result<()> {
        let _ = self
            .query_call(
                "UpdateAssumeRolePolicy",
                &[("RoleName", role_name), ("PolicyDocument", policy_json)],
            )
            .await?;
        Ok(())
    }

    /// Deletes an IAM Role (`Action=DeleteRole`), treating missing roles idempotently.
    pub async fn delete_role(&self, role_name: &str) -> Result<()> {
        ignore_not_found(
            self.query_call("DeleteRole", &[("RoleName", role_name)])
                .await
                .map(|_| ()),
        )
    }

    // =========================================================================
    // Inline & Attached User Policies CRUD
    // =========================================================================

    /// Creates or replaces an inline JSON policy attached to `user_name` (`Action=PutUserPolicy`).
    pub async fn put_user_policy(
        &self,
        user_name: &str,
        policy_name: &str,
        policy_json: &str,
    ) -> Result<()> {
        let _ = self
            .query_call(
                "PutUserPolicy",
                &[
                    ("UserName", user_name),
                    ("PolicyName", policy_name),
                    ("PolicyDocument", policy_json),
                ],
            )
            .await?;
        Ok(())
    }

    /// Fetches and percent-decodes an inline JSON policy attached to `user_name` (`Action=GetUserPolicy`).
    pub async fn get_user_policy(&self, user_name: &str, policy_name: &str) -> Result<Value> {
        let xml = self
            .query_call(
                "GetUserPolicy",
                &[("UserName", user_name), ("PolicyName", policy_name)],
            )
            .await?;
        decode_iam_xml_policy_document(&xml, "PolicyDocument")
    }

    /// Lists inline policy names embedded on `user_name` (`Action=ListUserPolicies`).
    pub async fn list_user_policies(&self, user_name: &str) -> Result<Vec<String>> {
        let xml = self
            .query_call("ListUserPolicies", &[("UserName", user_name)])
            .await?;
        Ok(parse_policy_name_members(&xml))
    }

    /// Deletes an inline user policy (`Action=DeleteUserPolicy`), idempotent on `NotFound`.
    pub async fn delete_user_policy(&self, user_name: &str, policy_name: &str) -> Result<()> {
        ignore_not_found(
            self.query_call(
                "DeleteUserPolicy",
                &[("UserName", user_name), ("PolicyName", policy_name)],
            )
            .await
            .map(|_| ()),
        )
    }

    /// Attaches a managed policy ARN to `user_name` (`Action=AttachUserPolicy`).
    pub async fn attach_user_policy(&self, user_name: &str, policy_arn: &str) -> Result<()> {
        let _ = self
            .query_call(
                "AttachUserPolicy",
                &[("UserName", user_name), ("PolicyArn", policy_arn)],
            )
            .await?;
        Ok(())
    }

    /// Detaches a managed policy ARN from `user_name` (`Action=DetachUserPolicy`), idempotent on `NotFound`.
    pub async fn detach_user_policy(&self, user_name: &str, policy_arn: &str) -> Result<()> {
        ignore_not_found(
            self.query_call(
                "DetachUserPolicy",
                &[("UserName", user_name), ("PolicyArn", policy_arn)],
            )
            .await
            .map(|_| ()),
        )
    }

    /// Lists managed policies attached to `user_name` (`Action=ListAttachedUserPolicies`).
    pub async fn list_attached_user_policies(
        &self,
        user_name: &str,
    ) -> Result<Vec<IamAttachedPolicy>> {
        let xml = self
            .query_call("ListAttachedUserPolicies", &[("UserName", user_name)])
            .await?;
        Ok(parse_attached_policies(&xml))
    }

    // =========================================================================
    // Inline & Attached Role Policies CRUD
    // =========================================================================

    /// Creates or replaces an inline JSON policy on `role_name` (`Action=PutRolePolicy`).
    pub async fn put_role_policy(
        &self,
        role_name: &str,
        policy_name: &str,
        policy_json: &str,
    ) -> Result<()> {
        let _ = self
            .query_call(
                "PutRolePolicy",
                &[
                    ("RoleName", role_name),
                    ("PolicyName", policy_name),
                    ("PolicyDocument", policy_json),
                ],
            )
            .await?;
        Ok(())
    }

    /// Fetches and percent-decodes an inline JSON policy attached to `role_name` (`Action=GetRolePolicy`).
    pub async fn get_role_policy(&self, role_name: &str, policy_name: &str) -> Result<Value> {
        let xml = self
            .query_call(
                "GetRolePolicy",
                &[("RoleName", role_name), ("PolicyName", policy_name)],
            )
            .await?;
        decode_iam_xml_policy_document(&xml, "PolicyDocument")
    }

    /// Lists inline policy names embedded on `role_name` (`Action=ListRolePolicies`).
    pub async fn list_role_policies(&self, role_name: &str) -> Result<Vec<String>> {
        let xml = self
            .query_call("ListRolePolicies", &[("RoleName", role_name)])
            .await?;
        Ok(parse_policy_name_members(&xml))
    }

    /// Deletes an inline role policy (`Action=DeleteRolePolicy`), idempotent on `NotFound`.
    pub async fn delete_role_policy(&self, role_name: &str, policy_name: &str) -> Result<()> {
        ignore_not_found(
            self.query_call(
                "DeleteRolePolicy",
                &[("RoleName", role_name), ("PolicyName", policy_name)],
            )
            .await
            .map(|_| ()),
        )
    }

    /// Attaches a managed policy ARN to `role_name` (`Action=AttachRolePolicy`).
    pub async fn attach_role_policy(&self, role_name: &str, policy_arn: &str) -> Result<()> {
        let _ = self
            .query_call(
                "AttachRolePolicy",
                &[("RoleName", role_name), ("PolicyArn", policy_arn)],
            )
            .await?;
        Ok(())
    }

    /// Detaches a managed policy ARN from `role_name` (`Action=DetachRolePolicy`), idempotent on `NotFound`.
    pub async fn detach_role_policy(&self, role_name: &str, policy_arn: &str) -> Result<()> {
        ignore_not_found(
            self.query_call(
                "DetachRolePolicy",
                &[("RoleName", role_name), ("PolicyArn", policy_arn)],
            )
            .await
            .map(|_| ()),
        )
    }

    /// Lists managed policies attached to `role_name` (`Action=ListAttachedRolePolicies`).
    pub async fn list_attached_role_policies(
        &self,
        role_name: &str,
    ) -> Result<Vec<IamAttachedPolicy>> {
        let xml = self
            .query_call("ListAttachedRolePolicies", &[("RoleName", role_name)])
            .await?;
        Ok(parse_attached_policies(&xml))
    }

    // =========================================================================
    // Customer-Managed Policies CRUD
    // =========================================================================

    /// Creates a customer-managed IAM policy (`Action=CreatePolicy`).
    pub async fn create_policy(
        &self,
        policy_name: &str,
        policy_json: &str,
        description: Option<&str>,
    ) -> Result<IamManagedPolicy> {
        let mut params = vec![
            ("PolicyName", policy_name),
            ("PolicyDocument", policy_json),
        ];
        if let Some(d) = description.filter(|s| !s.trim().is_empty()) {
            params.push(("Description", d));
        }
        let xml = self.query_call("CreatePolicy", &params).await?;
        parse_managed_policy_from_response(&xml)
    }

    /// Fetches metadata for a managed policy by ARN (`Action=GetPolicy`).
    pub async fn get_policy(&self, policy_arn: &str) -> Result<IamManagedPolicy> {
        let xml = self
            .query_call("GetPolicy", &[("PolicyArn", policy_arn)])
            .await?;
        parse_managed_policy_from_response(&xml)
    }

    /// Deletes a customer-managed IAM policy by ARN (`Action=DeletePolicy`), idempotent on `NotFound`.
    pub async fn delete_policy(&self, policy_arn: &str) -> Result<()> {
        ignore_not_found(
            self.query_call("DeletePolicy", &[("PolicyArn", policy_arn)])
                .await
                .map(|_| ()),
        )
    }

    // =========================================================================
    // Non-Destructive Permission Preview & Auto-Configurator
    // =========================================================================

    /// Inspects any existing inline policy on `user_name`, non-destructively preserves ALL existing
    /// `Deny` statements (plus `NothingPublic`) and unrelated custom `Allow` statements, computes
    /// the diff of newly added actions, and writes `put_user_policy` only when `apply == true`.
    pub async fn preview_or_apply_yggdryl_user_permissions(
        &self,
        user_name: &str,
        policy_name: &str,
        account_id: &str,
        extra_s3_buckets: &[String],
        apply: bool,
    ) -> Result<IamPermissionEnsureReport> {
        let existing_policy = match self.get_user_policy(user_name, policy_name).await {
            Ok(doc) => Some(doc),
            Err(Error::Io(ref io_err)) if io_err.kind() == io::ErrorKind::NotFound => None,
            Err(other) => return Err(other),
        };

        let desired =
            build_yggdryl_least_privilege_policy(account_id, extra_s3_buckets, true, true);
        let (merged_policy, added_actions, preserved_deny_statement_count) =
            merge_yggdryl_policy_non_destructive(existing_policy.as_ref(), &desired);

        if apply {
            let serialized = serde_json::to_string_pretty(&merged_policy)?;
            self.put_user_policy(user_name, policy_name, &serialized)
                .await?;
        }

        Ok(IamPermissionEnsureReport {
            user_name: user_name.to_string(),
            policy_name: policy_name.to_string(),
            account_id: account_id.to_string(),
            applied: apply,
            had_existing_policy: existing_policy.is_some(),
            preserved_deny_statement_count,
            added_actions,
            existing_policy,
            merged_policy,
        })
    }
}

/// Synthesizes Yggdryl's least-privilege IAM policy document for `account_id`:
/// - `sts:GetCallerIdentity` (`*`) and `sts:AssumeRole` (`arn:aws:iam::<account_id>:role/yggdryl-*`)
/// - `s3:ListAllMyBuckets` & `s3:GetBucketLocation` (`*`)
/// - `s3:*` scoped to `arn:aws:s3:::yggdryl-*`, `arn:aws:s3:::yggio-*` (+ `extra_s3_buckets`)
/// - `s3tables:*` scoped to `arn:aws:s3tables:*:<account_id>:bucket/*` (covering `eu-central-2`, `eu-central-1`, etc.)
/// - Bedrock discovery + runtime invoke actions when `include_bedrock == true`
/// - SageMaker endpoint discovery + invoke actions when `include_sagemaker == true`
/// - **Mandatory `NothingPublic` explicit `Deny`** blocking `s3:PutBucketPolicy`, `s3:DeleteBucketPolicy`,
///   `s3:PutBucketAcl`, `s3:PutObjectAcl`, and `s3:PutBucketPublicAccessBlock` on `*`.
pub fn build_yggdryl_least_privilege_policy(
    account_id: &str,
    extra_s3_buckets: &[String],
    include_bedrock: bool,
    include_sagemaker: bool,
) -> Value {
    let acct = {
        let t = account_id.trim();
        if t.is_empty() { "*" } else { t }
    };

    let mut s3_resources: Vec<String> = vec![
        "arn:aws:s3:::yggdryl-*".to_string(),
        "arn:aws:s3:::yggdryl-*/*".to_string(),
        "arn:aws:s3:::yggio-*".to_string(),
        "arn:aws:s3:::yggio-*/*".to_string(),
    ];
    for raw_b in extra_s3_buckets {
        let clean = raw_b
            .trim()
            .trim_start_matches("s3://")
            .trim_matches('/');
        let bucket_only = clean.split('/').next().unwrap_or("").trim();
        if !bucket_only.is_empty() {
            let bucket_arn = format!("arn:aws:s3:::{bucket_only}");
            let objects_arn = format!("arn:aws:s3:::{bucket_only}/*");
            if !s3_resources.contains(&bucket_arn) {
                s3_resources.push(bucket_arn);
            }
            if !s3_resources.contains(&objects_arn) {
                s3_resources.push(objects_arn);
            }
        }
    }

    let mut statements: Vec<Value> = vec![
        json!({
            "Sid": "YggdrylStsCallerIdentity",
            "Effect": "Allow",
            "Action": ["sts:GetCallerIdentity"],
            "Resource": "*"
        }),
        json!({
            "Sid": "YggdrylAssumeScopedRoles",
            "Effect": "Allow",
            "Action": ["sts:AssumeRole"],
            "Resource": format!("arn:aws:iam::{acct}:role/yggdryl-*")
        }),
        json!({
            "Sid": "YggdrylS3BucketDiscovery",
            "Effect": "Allow",
            "Action": [
                "s3:ListAllMyBuckets",
                "s3:GetBucketLocation"
            ],
            "Resource": "*"
        }),
        json!({
            "Sid": "YggdrylS3ScopedStorage",
            "Effect": "Allow",
            "Action": ["s3:*"],
            "Resource": s3_resources
        }),
        json!({
            "Sid": "YggdrylS3TablesMultiRegion",
            "Effect": "Allow",
            "Action": ["s3tables:*"],
            "Resource": [
                format!("arn:aws:s3tables:*:{acct}:bucket/*"),
                format!("arn:aws:s3tables:*:{acct}:bucket/*/*")
            ]
        }),
    ];

    if include_bedrock {
        statements.push(json!({
            "Sid": "YggdrylBedrockDiscoveryAndInvoke",
            "Effect": "Allow",
            "Action": [
                "bedrock:ListFoundationModels",
                "bedrock:GetFoundationModel",
                "bedrock:ListInferenceProfiles",
                "bedrock:GetInferenceProfile",
                "bedrock:InvokeModel",
                "bedrock:InvokeModelWithResponseStream"
            ],
            "Resource": "*"
        }));
    }

    if include_sagemaker {
        statements.push(json!({
            "Sid": "YggdrylSageMakerDiscoveryAndInvoke",
            "Effect": "Allow",
            "Action": [
                "sagemaker:ListEndpoints",
                "sagemaker:DescribeEndpoint",
                "sagemaker:InvokeEndpoint"
            ],
            "Resource": "*"
        }));
    }

    statements.push(nothing_public_deny_statement());

    json!({
        "Version": "2012-10-17",
        "Statement": statements
    })
}

/// Mandatory `NothingPublic` explicit `Deny` statement preventing public S3 bucket/object exposure.
pub fn nothing_public_deny_statement() -> Value {
    json!({
        "Sid": "NothingPublic",
        "Effect": "Deny",
        "Action": [
            "s3:PutBucketPolicy",
            "s3:DeleteBucketPolicy",
            "s3:PutBucketAcl",
            "s3:PutObjectAcl",
            "s3:PutBucketPublicAccessBlock"
        ],
        "Resource": "*"
    })
}

/// Merges `desired` Yggdryl policy statements with an optional `existing` inline policy non-destructively:
/// - Preserves every existing `Effect == "Deny"` statement verbatim.
/// - Ensures `NothingPublic` explicit `Deny` is always present.
/// - Preserves any custom non-`Yggdryl*` `Allow` statements from `existing`.
/// - Returns `(merged_policy, sorted_added_allow_actions, total_deny_statements)`.
pub fn merge_yggdryl_policy_non_destructive(
    existing: Option<&Value>,
    desired: &Value,
) -> (Value, Vec<String>, usize) {
    let existing_stmts = existing.map(extract_statement_vec).unwrap_or_default();
    let desired_stmts = extract_statement_vec(desired);

    let existing_allow_actions = collect_effect_actions(&existing_stmts, "Allow");

    let managed_sids: BTreeSet<String> = desired_stmts
        .iter()
        .filter_map(|s| s.get("Sid").and_then(|v| v.as_str()).map(ToString::to_string))
        .collect();

    let mut merged_stmts: Vec<Value> = Vec::new();
    let mut preserved_denies: Vec<Value> = Vec::new();
    let mut has_nothing_public = false;

    for stmt in &existing_stmts {
        let effect = stmt
            .get("Effect")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let sid = stmt.get("Sid").and_then(|v| v.as_str()).unwrap_or_default();
        if effect.eq_ignore_ascii_case("Deny") {
            if sid == "NothingPublic" {
                has_nothing_public = true;
            }
            preserved_denies.push(stmt.clone());
        } else if !sid.starts_with("Yggdryl") && !managed_sids.contains(sid) {
            merged_stmts.push(stmt.clone());
        }
    }

    for stmt in &desired_stmts {
        let effect = stmt
            .get("Effect")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if !effect.eq_ignore_ascii_case("Deny") {
            merged_stmts.push(stmt.clone());
        }
    }

    merged_stmts.extend(preserved_denies);
    if !has_nothing_public {
        merged_stmts.push(nothing_public_deny_statement());
    }

    let merged_allow_actions = collect_effect_actions(&merged_stmts, "Allow");
    let added_actions: Vec<String> = merged_allow_actions
        .difference(&existing_allow_actions)
        .cloned()
        .collect();

    let total_denies = merged_stmts
        .iter()
        .filter(|s| {
            s.get("Effect")
                .and_then(|v| v.as_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("Deny"))
        })
        .count();

    let merged_doc = json!({
        "Version": "2012-10-17",
        "Statement": merged_stmts
    });

    (merged_doc, added_actions, total_denies)
}

fn extract_statement_vec(doc: &Value) -> Vec<Value> {
    match doc.get("Statement") {
        Some(Value::Array(arr)) => arr.clone(),
        Some(obj @ Value::Object(_)) => vec![obj.clone()],
        _ => Vec::new(),
    }
}

fn collect_effect_actions(stmts: &[Value], target_effect: &str) -> BTreeSet<String> {
    let mut actions = BTreeSet::new();
    for stmt in stmts {
        let effect = stmt
            .get("Effect")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if !effect.eq_ignore_ascii_case(target_effect) {
            continue;
        }
        match stmt.get("Action") {
            Some(Value::String(s)) => {
                actions.insert(s.clone());
            }
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        actions.insert(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    actions
}

fn ignore_not_found(res: Result<()>) -> Result<()> {
    match res {
        Ok(()) => Ok(()),
        Err(Error::Io(ref io_err)) if io_err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(other) => Err(other),
    }
}

fn parse_iam_user_from_response(xml: &str) -> Result<IamUser> {
    let block = extract_first_xml_block(xml, "User").unwrap_or(xml);
    parse_iam_user_block(block).ok_or_else(|| {
        Error::Network(format!("IAM response missing <User> metadata: {}", xml.trim()))
    })
}

fn parse_iam_user_block(block: &str) -> Option<IamUser> {
    let user_name = extract_xml_text(block, "UserName")?;
    let create_date = extract_xml_text(block, "CreateDate");
    let create_date_ns = create_date.as_deref().and_then(parse_rfc3339_to_ns);
    Some(IamUser {
        user_id: extract_xml_text(block, "UserId").unwrap_or_default(),
        user_name,
        arn: extract_xml_text(block, "Arn").unwrap_or_default(),
        path: extract_xml_text(block, "Path").unwrap_or_else(|| "/".to_string()),
        create_date,
        create_date_ns,
    })
}

fn parse_iam_role_from_response(xml: &str) -> Result<IamRole> {
    let block = extract_first_xml_block(xml, "Role").unwrap_or(xml);
    parse_iam_role_block(block).ok_or_else(|| {
        Error::Network(format!("IAM response missing <Role> metadata: {}", xml.trim()))
    })
}

fn parse_iam_role_block(block: &str) -> Option<IamRole> {
    let role_name = extract_xml_text(block, "RoleName")?;
    let create_date = extract_xml_text(block, "CreateDate");
    let create_date_ns = create_date.as_deref().and_then(parse_rfc3339_to_ns);
    let assume_role_policy_document = extract_xml_text(block, "AssumeRolePolicyDocument")
        .and_then(|raw| percent_decode(&raw).ok())
        .and_then(|decoded| serde_json::from_str::<Value>(decoded.trim()).ok());
    let max_session_duration_secs = extract_xml_text(block, "MaxSessionDuration")
        .and_then(|s| s.trim().parse::<u64>().ok());

    Some(IamRole {
        role_id: extract_xml_text(block, "RoleId").unwrap_or_default(),
        role_name,
        arn: extract_xml_text(block, "Arn").unwrap_or_default(),
        path: extract_xml_text(block, "Path").unwrap_or_else(|| "/".to_string()),
        description: extract_xml_text(block, "Description").filter(|s| !s.is_empty()),
        assume_role_policy_document,
        max_session_duration_secs,
        create_date,
        create_date_ns,
    })
}

fn parse_managed_policy_from_response(xml: &str) -> Result<IamManagedPolicy> {
    let block = extract_first_xml_block(xml, "Policy").unwrap_or(xml);
    let policy_name = extract_xml_text(block, "PolicyName").ok_or_else(|| {
        Error::Network(format!(
            "IAM response missing <PolicyName>: {}",
            xml.trim()
        ))
    })?;
    let create_date = extract_xml_text(block, "CreateDate");
    let create_date_ns = create_date.as_deref().and_then(parse_rfc3339_to_ns);
    Ok(IamManagedPolicy {
        policy_name,
        policy_id: extract_xml_text(block, "PolicyId").unwrap_or_default(),
        arn: extract_xml_text(block, "Arn").unwrap_or_default(),
        path: extract_xml_text(block, "Path").unwrap_or_else(|| "/".to_string()),
        default_version_id: extract_xml_text(block, "DefaultVersionId"),
        attachment_count: extract_xml_text(block, "AttachmentCount")
            .and_then(|s| s.trim().parse::<u64>().ok()),
        description: extract_xml_text(block, "Description").filter(|s| !s.is_empty()),
        create_date,
        create_date_ns,
    })
}

fn decode_iam_xml_policy_document(xml: &str, tag: &str) -> Result<Value> {
    let raw = extract_xml_text(xml, tag).ok_or_else(|| {
        Error::Network(format!(
            "IAM response missing <{tag}> element: {}",
            xml.trim()
        ))
    })?;
    let decoded = percent_decode(raw.trim())?;
    serde_json::from_str::<Value>(decoded.trim()).map_err(Error::from)
}

fn parse_policy_name_members(xml: &str) -> Vec<String> {
    let scope = extract_first_xml_block(xml, "PolicyNames").unwrap_or(xml);
    extract_all_xml_blocks(scope, "member")
        .into_iter()
        .map(|m| unescape_xml_entities(m.trim()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_attached_policies(xml: &str) -> Vec<IamAttachedPolicy> {
    let scope = extract_first_xml_block(xml, "AttachedPolicies").unwrap_or(xml);
    let mut out = Vec::new();
    for member in extract_all_xml_blocks(scope, "member") {
        if let (Some(name), Some(arn)) = (
            extract_xml_text(member, "PolicyName"),
            extract_xml_text(member, "PolicyArn"),
        ) {
            out.push(IamAttachedPolicy {
                policy_name: name,
                policy_arn: arn,
            });
        }
    }
    out
}

fn xml_is_truncated(xml: &str) -> bool {
    extract_xml_text(xml, "IsTruncated")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

fn extract_first_xml_block<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)?;
    let after = &xml[s + open.len()..];
    let e = after.find(&close)?;
    Some(&after[..e])
}

fn extract_all_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let after = &rest[s + open.len()..];
        let Some(e) = after.find(&close) else {
            break;
        };
        out.push(&after[..e]);
        rest = &after[e + close.len()..];
    }
    out
}

fn extract_xml_text(xml: &str, tag: &str) -> Option<String> {
    extract_first_xml_block(xml, tag).map(|raw| unescape_xml_entities(raw.trim()))
}
