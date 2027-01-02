//! HTTP/HTTPS Proxy Configuration (`HttpProxyConfig`), `NO_PROXY` Domain/Wildcard/Port
//! Bypass Matching, Environment Discovery, and Proxy URL Credential Extraction.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::uri::percent_decode;

/// HTTP/HTTPS proxy routing and `NO_PROXY` bypass configuration for [`crate::http::HttpSession`].
///
/// Supports environment auto-discovery (`HTTPS_PROXY`/`https_proxy`, `HTTP_PROXY`/`http_proxy`,
/// `ALL_PROXY`/`all_proxy`, `NO_PROXY`/`no_proxy`), explicit `proxy_username` / `proxy_password`,
/// and inline proxy URL userinfo (`http://user:pass@proxy.example.com:8080`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpProxyConfig {
    /// Proxy URL for `http://` (and `ws://`) requests.
    pub http_proxy: Option<String>,
    /// Proxy URL for `https://` (and `wss://` / `hf://`) requests.
    pub https_proxy: Option<String>,
    /// Fallback proxy URL applied when a scheme-specific proxy is not set.
    pub all_proxy: Option<String>,
    /// Bypass rules (`*`, `localhost`, `127.0.0.1`, `::1`, `.example.com`, `example.com`, `host:port`).
    pub no_proxy: Vec<String>,
    /// Optional explicit proxy Basic-Auth username (overrides proxy URL userinfo if set).
    pub proxy_username: Option<String>,
    /// Optional explicit proxy Basic-Auth password.
    pub proxy_password: Option<String>,
    /// Master toggle enabling proxy routing (`false` disables all proxies including environment defaults).
    pub enabled: bool,
}

impl Default for HttpProxyConfig {
    fn default() -> Self {
        Self {
            http_proxy: None,
            https_proxy: None,
            all_proxy: None,
            no_proxy: Vec::new(),
            proxy_username: None,
            proxy_password: None,
            enabled: true,
        }
    }
}

impl fmt::Debug for HttpProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpProxyConfig")
            .field(
                "http_proxy",
                &self.http_proxy.as_deref().map(redact_proxy_url),
            )
            .field(
                "https_proxy",
                &self.https_proxy.as_deref().map(redact_proxy_url),
            )
            .field(
                "all_proxy",
                &self.all_proxy.as_deref().map(redact_proxy_url),
            )
            .field("no_proxy", &self.no_proxy)
            .field("proxy_username", &self.proxy_username)
            .field(
                "proxy_password",
                &self.proxy_password.as_ref().map(|_| "<REDACTED>"),
            )
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl HttpProxyConfig {
    /// Creates an empty, enabled `HttpProxyConfig` with no proxies configured.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an explicitly disabled `HttpProxyConfig` (`enabled = false`), bypassing all proxies.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Auto-discovers proxy settings from standard environment variables:
    /// `HTTPS_PROXY` / `https_proxy`, `HTTP_PROXY` / `http_proxy`,
    /// `ALL_PROXY` / `all_proxy`, and `NO_PROXY` / `no_proxy`.
    pub fn from_env() -> Self {
        // Respect standard CGI safety guard: ignore uppercase `HTTP_PROXY` when `REQUEST_METHOD` is set.
        let in_cgi = std::env::var_os("REQUEST_METHOD").is_some();
        let http_proxy = if in_cgi {
            non_empty_env("http_proxy")
        } else {
            non_empty_env("HTTP_PROXY").or_else(|| non_empty_env("http_proxy"))
        };
        let https_proxy = non_empty_env("HTTPS_PROXY").or_else(|| non_empty_env("https_proxy"));
        let all_proxy = non_empty_env("ALL_PROXY").or_else(|| non_empty_env("all_proxy"));
        let no_proxy_raw = non_empty_env("NO_PROXY").or_else(|| non_empty_env("no_proxy"));

        Self::from_raw_values(
            http_proxy.as_deref(),
            https_proxy.as_deref(),
            all_proxy.as_deref(),
            no_proxy_raw.as_deref(),
        )
    }

    /// Builds an `HttpProxyConfig` from explicit optional raw environment-style strings.
    pub fn from_raw_values(
        http_proxy: Option<&str>,
        https_proxy: Option<&str>,
        all_proxy: Option<&str>,
        no_proxy_csv: Option<&str>,
    ) -> Self {
        let clean_opt = |opt: Option<&str>| -> Option<String> {
            opt.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        let no_proxy = no_proxy_csv
            .map(parse_no_proxy_list)
            .unwrap_or_default();

        Self {
            http_proxy: clean_opt(http_proxy),
            https_proxy: clean_opt(https_proxy),
            all_proxy: clean_opt(all_proxy),
            no_proxy,
            proxy_username: None,
            proxy_password: None,
            enabled: true,
        }
    }

    /// Fluent builder setting `http_proxy`.
    pub fn with_http_proxy(mut self, proxy_url: impl Into<String>) -> Self {
        let s = proxy_url.into().trim().to_string();
        self.http_proxy = if s.is_empty() { None } else { Some(s) };
        self
    }

    /// Fluent builder setting `https_proxy`.
    pub fn with_https_proxy(mut self, proxy_url: impl Into<String>) -> Self {
        let s = proxy_url.into().trim().to_string();
        self.https_proxy = if s.is_empty() { None } else { Some(s) };
        self
    }

    /// Fluent builder setting `all_proxy`.
    pub fn with_all_proxy(mut self, proxy_url: impl Into<String>) -> Self {
        let s = proxy_url.into().trim().to_string();
        self.all_proxy = if s.is_empty() { None } else { Some(s) };
        self
    }

    /// Fluent builder setting `no_proxy` rules from an iterator of rule strings (or comma-separated lists).
    pub fn with_no_proxy<I, S>(mut self, rules: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut parsed = Vec::new();
        for item in rules {
            parsed.extend(parse_no_proxy_list(item.as_ref()));
        }
        self.no_proxy = parsed;
        self
    }

    /// Fluent builder attaching explicit proxy Basic authentication credentials.
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.proxy_username = Some(username.into());
        self.proxy_password = Some(password.into());
        self
    }

    /// Fluent builder toggling `enabled`.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Returns `true` when proxy routing is enabled and at least one proxy URL is configured.
    pub fn has_any_proxy(&self) -> bool {
        self.enabled
            && (self
                .http_proxy
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
                || self
                    .https_proxy
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                || self
                    .all_proxy
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false))
    }

    /// Evaluates whether `(host, port)` should bypass proxy routing according to `enabled` and `no_proxy`.
    ///
    /// Supported `NO_PROXY` rule forms:
    /// - `*` wildcard matching all hosts
    /// - Exact host / IPv4 / IPv6 literals when listed (`localhost`, `127.0.0.1`, `::1`, `[::1]`)
    /// - Leading-dot `.example.com` and bare `example.com` domain suffix matching
    /// - Subdomain wildcard `*.example.com` matching strict subdomains (`api.example.com`)
    /// - Explicit `host:port`, `.example.com:8443`, and `[::1]:8080` port-scoped rules
    pub fn should_bypass(&self, host: &str, port: Option<u16>) -> bool {
        if !self.enabled {
            return true;
        }
        let (norm_host, inline_port) = split_host_and_optional_port(host);
        if norm_host.is_empty() {
            return true;
        }
        let target_port = port.or(inline_port);

        for raw_rule in &self.no_proxy {
            let trimmed = raw_rule.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "*" {
                return true;
            }

            // Strip optional scheme (`http://`) and trailing path (`/`) if present in NO_PROXY entry.
            let without_scheme = trimmed
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(trimmed);
            let authority_part = without_scheme
                .split('/')
                .next()
                .unwrap_or(without_scheme)
                .trim();
            if authority_part == "*" {
                return true;
            }

            let (rule_host, rule_port) = split_host_and_optional_port(authority_part);
            if rule_host.is_empty() {
                continue;
            }
            if let Some(rp) = rule_port {
                if target_port != Some(rp) {
                    continue;
                }
            }

            if rule_host == "*" {
                return true;
            }

            // Strict subdomain wildcard: `*.example.com` matches `sub.example.com` (not bare `example.com`).
            if let Some(sub_suffix) = rule_host.strip_prefix("*.") {
                let clean_suffix = sub_suffix.trim_end_matches('.');
                if !clean_suffix.is_empty() && has_strict_subdomain_suffix(&norm_host, clean_suffix) {
                    return true;
                }
                continue;
            }

            // Leading-dot `.example.com` or bare `example.com` domain suffix / exact host match.
            let clean_rule = rule_host.trim_start_matches('.').trim_end_matches('.');
            if clean_rule.is_empty() {
                continue;
            }
            if norm_host == clean_rule {
                return true;
            }
            if !is_ip_literal(&norm_host) && has_strict_subdomain_suffix(&norm_host, clean_rule) {
                return true;
            }
        }

        false
    }

    /// Resolves the effective proxy URL for `(scheme, host, port)`, returning `None` when disabled,
    /// bypassed by `no_proxy`, or unconfigured for `scheme`.
    pub fn proxy_for_scheme(&self, scheme: &str, host: &str, port: Option<u16>) -> Option<&str> {
        if !self.enabled {
            return None;
        }
        let norm_scheme = scheme.trim().to_ascii_lowercase();
        let effective_port = port.or_else(|| default_port_for_scheme(&norm_scheme));
        if self.should_bypass(host, effective_port) {
            return None;
        }
        let selected = match norm_scheme.as_str() {
            "https" | "wss" | "hf" | "huggingface" => self
                .https_proxy
                .as_deref()
                .or(self.all_proxy.as_deref()),
            "http" | "ws" => self
                .http_proxy
                .as_deref()
                .or(self.all_proxy.as_deref()),
            _ => self
                .all_proxy
                .as_deref()
                .or(self.https_proxy.as_deref())
                .or(self.http_proxy.as_deref()),
        };
        selected.map(str::trim).filter(|s| !s.is_empty())
    }

    /// Resolves `(clean_proxy_url_without_userinfo, Option<(username, password)>)` for `raw_proxy_url`,
    /// preferring explicit `proxy_username` / `proxy_password` on `self` over inline URL userinfo.
    pub fn resolve_proxy_endpoint_and_auth(
        &self,
        raw_proxy_url: &str,
    ) -> (String, Option<(String, String)>) {
        let (clean_url, url_creds) = parse_proxy_url_credentials(raw_proxy_url);
        let explicit_creds = self
            .proxy_username
            .as_ref()
            .filter(|u| !u.is_empty())
            .map(|u| (u.clone(), self.proxy_password.clone().unwrap_or_default()));
        (clean_url, explicit_creds.or(url_creds))
    }
}

/// Parses an HTTP/SOCKS proxy URL (such as `"http://user:pass@proxy.corp:8080"` or `"proxy.corp:8080"`),
/// returning `(normalized_proxy_url_without_userinfo, Option<(decoded_username, decoded_password)>)`.
pub fn parse_proxy_url_credentials(raw_proxy_url: &str) -> (String, Option<(String, String)>) {
    let trimmed = raw_proxy_url.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    let (scheme_prefix, remainder) = match trimmed.split_once("://") {
        Some((sch, rest)) => (format!("{}://", sch.trim().to_ascii_lowercase()), rest),
        None => ("http://".to_string(), trimmed),
    };
    let (authority_part, path_suffix) = match remainder.find('/') {
        Some(idx) => (&remainder[..idx], &remainder[idx..]),
        None => (remainder, ""),
    };
    if let Some((userinfo, host_port)) = authority_part.rsplit_once('@') {
        let (raw_user, raw_pass) = match userinfo.split_once(':') {
            Some((u, p)) => (u, p),
            None => (userinfo, ""),
        };
        let user = percent_decode(raw_user).unwrap_or_else(|_| raw_user.to_string());
        let pass = percent_decode(raw_pass).unwrap_or_else(|_| raw_pass.to_string());
        let clean_url = format!("{scheme_prefix}{host_port}{path_suffix}");
        let creds = if user.is_empty() && pass.is_empty() {
            None
        } else {
            Some((user, pass))
        };
        (clean_url, creds)
    } else {
        (format!("{scheme_prefix}{authority_part}{path_suffix}"), None)
    }
}

fn redact_proxy_url(raw: &str) -> String {
    let (clean, creds) = parse_proxy_url_credentials(raw);
    if let Some((user, _)) = creds {
        if let Some((sch, rest)) = clean.split_once("://") {
            return format!("{sch}://{user}:<REDACTED>@{rest}");
        }
    }
    clean
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_no_proxy_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" | "hf" | "huggingface" => Some(443),
        _ => None,
    }
}

/// Splits `host`, `host:port`, `[::1]`, or `[::1]:8080` into `(lowercase_unbracketed_host, Option<u16>)`.
fn split_host_and_optional_port(raw: &str) -> (String, Option<u16>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        if let Some((ipv6, rest)) = after_open.split_once(']') {
            let port = rest
                .strip_prefix(':')
                .and_then(|p| p.trim().parse::<u16>().ok());
            return (ipv6.trim().to_ascii_lowercase(), port);
        }
    }
    // Unbracketed IPv6 literal has multiple colons (e.g. `::1`, `fe80::1`) and no port delimiter.
    let colon_count = trimmed.bytes().filter(|&b| b == b':').count();
    if colon_count > 1 {
        return (trimmed.to_ascii_lowercase(), None);
    }
    if colon_count == 1 {
        if let Some((h, p_str)) = trimmed.rsplit_once(':') {
            if let Ok(port) = p_str.trim().parse::<u16>() {
                return (h.trim().trim_end_matches('.').to_ascii_lowercase(), Some(port));
            }
        }
    }
    (
        trimmed.trim_end_matches('.').to_ascii_lowercase(),
        None,
    )
}

fn has_strict_subdomain_suffix(host: &str, domain: &str) -> bool {
    host.len() > domain.len()
        && host.ends_with(domain)
        && host.as_bytes().get(host.len() - domain.len() - 1) == Some(&b'.')
}

fn is_ip_literal(host: &str) -> bool {
    if host.contains(':') {
        return true; // IPv6
    }
    // Simple IPv4 check: 4 dot-separated decimal octets
    let mut parts = host.split('.');
    let mut count = 0usize;
    for part in &mut parts {
        if part.parse::<u8>().is_err() {
            return false;
        }
        count += 1;
    }
    count == 4
}
