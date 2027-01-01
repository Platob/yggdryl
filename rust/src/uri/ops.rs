//! Shared generic path operations, trailing-slash & slash-deduplication normalization,
//! filename/stem/extension helpers, URI merging/relative resolution, and deterministic
//! SHA-256 / FNV-1a hashing backing `BaseURI`, `BaseURL`, and `BaseURN`.

use std::path::PathBuf;

use futures_util::StreamExt;
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::uri::{
    BaseURI, Scheme, StreamBatchConfig, URI, encode_canonical_segments, normalize_dot_segments,
    percent_decode, percent_encode_segment,
};

/// Splits a URI `path()` into `(urn_prefix, slash_body)` so path operations (`join`,
/// `parent`, `file_name`, `set_extension`, `dedup_path`, ...) work identically across
/// hierarchical URLs (`file://`, `mem://`, `https://`, `s3://`) and URNs (`lrn:`, `mrn:`, `arn:`, `urn:`).
pub(crate) fn split_prefix_and_body<'a>(scheme: &Scheme, path: &'a str) -> (&'a str, &'a str) {
    match scheme {
        Scheme::Arn => {
            // `partition:service:region:account_id:resource` -> keep first 4 colons in prefix.
            let mut colons = 0usize;
            for (idx, ch) in path.char_indices() {
                if ch == ':' {
                    colons += 1;
                    if colons == 4 {
                        return (&path[..=idx], &path[idx + 1..]);
                    }
                }
            }
            ("", path)
        }
        Scheme::Lrn | Scheme::Mrn | Scheme::Urn => match path.find(':') {
            Some(idx) => (&path[..=idx], &path[idx + 1..]),
            None => ("", path),
        },
        _ => ("", path),
    }
}

/// Normalizes a slash-separated path body: converts `\` -> `/`, collapses duplicate slashes (`///`),
/// resolves `.` and `..`, optionally preserves Windows drive letters (`C:`) and explicit trailing `/`.
pub fn normalize_slash_path(
    raw: &str,
    leading_slash: bool,
    preserve_windows_drive: bool,
    preserve_trailing_slash: bool,
    percent_encode_segs: bool,
) -> String {
    let slashed = raw.replace('\\', "/");
    let had_trailing = slashed.ends_with('/');
    let raw_segs: Vec<&str> = slashed.split('/').filter(|s| !s.is_empty()).collect();
    let normalized = normalize_dot_segments(raw_segs, preserve_windows_drive);

    if normalized.is_empty() {
        return if leading_slash {
            "/".to_string()
        } else {
            String::new()
        };
    }

    let formatted: Vec<String> = normalized
        .into_iter()
        .enumerate()
        .map(|(idx, seg)| {
            if preserve_windows_drive && idx == 0 && is_win_drive(&seg) {
                let upper = (seg.as_bytes()[0] as char).to_ascii_uppercase();
                format!("{upper}:")
            } else if percent_encode_segs {
                percent_encode_segment(&seg)
            } else {
                seg
            }
        })
        .collect();

    let mut out = if leading_slash {
        format!("/{}", formatted.join("/"))
    } else {
        formatted.join("/")
    };

    if preserve_trailing_slash && had_trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Returns decoded non-empty path segments for any `BaseURI`.
pub(crate) fn uri_path_parts<U: BaseURI + ?Sized>(uri: &U) -> Vec<String> {
    let scheme = uri.scheme_kind();
    let (_, body) = split_prefix_and_body(&scheme, uri.path());
    body.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s).unwrap_or_else(|_| s.to_string()))
        .collect()
}

/// Returns the decoded final filename segment, or `None` for root or trailing-slash directory paths.
pub(crate) fn uri_file_name<U: BaseURI + ?Sized>(uri: &U) -> Option<String> {
    let scheme = uri.scheme_kind();
    let (_, body) = split_prefix_and_body(&scheme, uri.path());
    if body.is_empty() || body == "/" || body.ends_with('/') {
        return None;
    }
    let last = body.rsplit('/').find(|s| !s.is_empty())?;
    Some(percent_decode(last).unwrap_or_else(|_| last.to_string()))
}

/// Returns the filename stem (filename without its final `.ext`), preserving dotfiles like `.gitignore`.
pub(crate) fn uri_file_stem<U: BaseURI + ?Sized>(uri: &U) -> Option<String> {
    let name = uri_file_name(uri)?;
    match name.rsplit_once('.') {
        Some(("", _)) => Some(name), // leading dot only (`.gitignore`)
        Some((stem, ext)) if !ext.is_empty() => Some(stem.to_string()),
        _ => Some(name),
    }
}

/// Returns the final extension without leading `.`, or `None` if absent or dotfile-only.
pub(crate) fn uri_extension<U: BaseURI + ?Sized>(uri: &U) -> Option<String> {
    let name = uri_file_name(uri)?;
    match name.rsplit_once('.') {
        Some(("", _)) => None,
        Some((_, ext)) if !ext.is_empty() => Some(ext.to_string()),
        _ => None,
    }
}

/// Computes the parent path string (preserving URN prefix if any), or `None` if already at root.
pub(crate) fn uri_parent_path<U: BaseURI + ?Sized>(uri: &U) -> Option<String> {
    let scheme = uri.scheme_kind();
    let (prefix, body) = split_prefix_and_body(&scheme, uri.path());
    let is_urn = scheme.is_urn();
    let trimmed = body.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let mut segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    // Never pop a Windows drive root (`C:`) into empty path.
    if !is_urn && segs.len() == 1 && is_win_drive(segs[0]) {
        return None;
    }
    segs.pop();

    if is_urn {
        if segs.is_empty() {
            return None;
        }
        Some(format!("{prefix}{}", segs.join("/")))
    } else if segs.is_empty() {
        Some("/".to_string())
    } else {
        Some(format!("/{}", segs.join("/")))
    }
}

/// Joins `relative` onto `uri`'s path, normalizing slashes, deduplicating `//`, collapsing `.`/`..`,
/// and preserving an explicit trailing `/` on `relative`.
pub(crate) fn join_uri_path<U: BaseURI + ?Sized>(uri: &U, relative: &str) -> String {
    let scheme = uri.scheme_kind();
    let (prefix, body) = split_prefix_and_body(&scheme, uri.path());
    let is_urn = scheme.is_urn();
    let rel_slashed = relative.trim().replace('\\', "/");
    let preserve_trailing = rel_slashed.ends_with('/');
    let rel_clean = rel_slashed.trim_start_matches('/');

    let combined = if body.is_empty() || body == "/" {
        rel_clean.to_string()
    } else if rel_clean.is_empty() {
        if preserve_trailing && !body.ends_with('/') {
            format!("{body}/")
        } else {
            body.to_string()
        }
    } else {
        format!("{}/{}", body.trim_end_matches('/'), rel_clean)
    };

    let decoded = percent_decode(&combined).unwrap_or(combined);
    let normalized = normalize_slash_path(
        &decoded,
        !is_urn,
        scheme == Scheme::Local,
        preserve_trailing,
        !is_urn,
    );
    format!("{prefix}{normalized}")
}

/// Replaces the final filename segment (or appends if directory/root).
pub(crate) fn replace_uri_file_name<U: BaseURI + ?Sized>(uri: &U, new_name: &str) -> String {
    let clean_name = new_name.trim().replace('\\', "/");
    let clean_name = clean_name.trim_matches('/');
    let scheme = uri.scheme_kind();
    let (prefix, body) = split_prefix_and_body(&scheme, uri.path());
    let is_urn = scheme.is_urn();

    let mut segs: Vec<String> = body
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s).unwrap_or_else(|_| s.to_string()))
        .collect();

    if !body.ends_with('/') && !segs.is_empty() {
        // Don't replace a bare Windows drive letter `C:`.
        if !(segs.len() == 1 && !is_urn && is_win_drive(&segs[0])) {
            segs.pop();
        }
    }
    if !clean_name.is_empty() {
        for part in clean_name.split('/').filter(|s| !s.is_empty()) {
            segs.push(part.to_string());
        }
    }

    let joined = segs.join("/");
    let normalized = normalize_slash_path(
        &joined,
        !is_urn,
        scheme == Scheme::Local,
        false,
        !is_urn,
    );
    format!("{prefix}{normalized}")
}

/// Replaces, appends, or removes the extension on the final filename segment.
pub(crate) fn replace_uri_extension<U: BaseURI + ?Sized>(
    uri: &U,
    ext: Option<&str>,
) -> Option<String> {
    let stem = uri_file_stem(uri)?;
    let new_name = match ext
        .map(|e| e.trim().trim_start_matches('.'))
        .filter(|e| !e.is_empty())
    {
        Some(clean_ext) => format!("{stem}.{clean_ext}"),
        None => stem,
    };
    Some(replace_uri_file_name(uri, &new_name))
}

/// Replaces the filename stem while keeping the existing extension intact.
pub(crate) fn replace_uri_file_stem<U: BaseURI + ?Sized>(uri: &U, new_stem: &str) -> String {
    let clean_stem = new_stem.trim();
    let new_name = match uri_extension(uri) {
        Some(ext) => format!("{clean_stem}.{ext}"),
        None => clean_stem.to_string(),
    };
    replace_uri_file_name(uri, &new_name)
}

/// Inserts `suffix` right before the file extension (`"smol.gguf"` + `"-refined"` -> `"smol-refined.gguf"`).
pub(crate) fn append_suffix_before_ext<U: BaseURI + ?Sized>(
    uri: &U,
    suffix: &str,
) -> Option<String> {
    let stem = uri_file_stem(uri)?;
    let new_name = match uri_extension(uri) {
        Some(ext) => format!("{stem}{suffix}.{ext}"),
        None => format!("{stem}{suffix}"),
    };
    Some(replace_uri_file_name(uri, &new_name))
}

/// Ensures or strips a trailing slash on `uri`'s path cleanly without duplicating `/`.
pub(crate) fn set_trailing_slash_str<U: BaseURI + ?Sized>(uri: &U, trailing: bool) -> String {
    let scheme = uri.scheme_kind();
    let (prefix, body) = split_prefix_and_body(&scheme, uri.path());
    let is_urn = scheme.is_urn();
    let decoded = percent_decode(body).unwrap_or_else(|_| body.to_string());
    let mut normalized = normalize_slash_path(
        &decoded,
        !is_urn,
        scheme == Scheme::Local,
        false,
        !is_urn,
    );
    if trailing && !normalized.is_empty() && !normalized.ends_with('/') {
        normalized.push('/');
    }
    format!("{prefix}{normalized}")
}

/// Deduplicates duplicate slashes and collapses `.` / `..` segments in `uri`'s path,
/// preserving an intentional single trailing `/` if originally present.
pub(crate) fn dedup_uri_path_str<U: BaseURI + ?Sized>(uri: &U) -> String {
    let scheme = uri.scheme_kind();
    let (prefix, body) = split_prefix_and_body(&scheme, uri.path());
    let is_urn = scheme.is_urn();
    let had_trailing = body.ends_with('/') && body != "/";
    let decoded = percent_decode(body).unwrap_or_else(|_| body.to_string());
    let mut normalized = normalize_slash_path(
        &decoded,
        !is_urn,
        scheme == Scheme::Local,
        false,
        !is_urn,
    );
    if had_trailing && !normalized.is_empty() && !normalized.ends_with('/') {
        normalized.push('/');
    }
    format!("{prefix}{normalized}")
}

/// Computes the relative slash-separated path from `base` to `target` when both share the
/// same scheme and authority/host.
pub(crate) fn relative_path_between<A: BaseURI + ?Sized, B: BaseURI + ?Sized>(
    target: &A,
    base: &B,
) -> Option<String> {
    if target.scheme_kind() != base.scheme_kind() || target.host_header() != base.host_header() {
        return None;
    }
    let t_parts = uri_path_parts(target);
    let b_parts = uri_path_parts(base);
    if b_parts.len() > t_parts.len() {
        return None;
    }
    for (tp, bp) in t_parts.iter().zip(b_parts.iter()) {
        if tp != bp {
            return None;
        }
    }
    Some(t_parts[b_parts.len()..].join("/"))
}

/// Segment-aware prefix check (`"/models/v1"` starts with `"/models"`, NOT `"/mod"`).
pub(crate) fn path_starts_with<U: BaseURI + ?Sized>(uri: &U, prefix: &str) -> bool {
    let parts = uri_path_parts(uri);
    let p_parts: Vec<String> = prefix
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s).unwrap_or_else(|_| s.to_string()))
        .collect();
    if p_parts.len() > parts.len() {
        return false;
    }
    parts.iter().zip(p_parts.iter()).all(|(a, b)| a == b)
}

/// Segment-aware suffix check (`"/a/b/c.gguf"` ends with `"b/c.gguf"`).
pub(crate) fn path_ends_with<U: BaseURI + ?Sized>(uri: &U, suffix: &str) -> bool {
    let parts = uri_path_parts(uri);
    let s_parts: Vec<String> = suffix
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s).unwrap_or_else(|_| s.to_string()))
        .collect();
    if s_parts.len() > parts.len() {
        return false;
    }
    let offset = parts.len() - s_parts.len();
    parts[offset..].iter().zip(s_parts.iter()).all(|(a, b)| a == b)
}

/// Merges `overlay` onto `base` into a unified `URI`:
/// - Authority: `overlay`'s non-empty authority overrides `base`'s authority (if compatible)
/// - Path: joins `overlay`'s path onto `base` cleanly (deduplicating slashes & dot-segments)
/// - Query: merges query pairs with deduplication (`overlay` overrides matching keys)
/// - Fragment: `overlay`'s fragment overrides `base`'s fragment when present
pub fn merge_uris<A: BaseURI + ?Sized, B: BaseURI + ?Sized>(
    base: &A,
    overlay: &B,
) -> Result<URI> {
    let mut merged = base.to_uri()?;

    // If overlay brings an explicit non-empty authority and compatible scheme, update authority.
    if let Some(auth) = overlay.authority() {
        if !auth.host.is_empty() && !merged.scheme_kind().is_urn() {
            let _ = merged.set_authority(Some(auth.clone()));
        }
    }

    // Merge paths cleanly when overlay carries a non-root path.
    let ov_scheme = overlay.scheme_kind();
    let (_, ov_body) = split_prefix_and_body(&ov_scheme, overlay.path());
    if !ov_body.is_empty() && ov_body != "/" {
        merged.join_path_in_place(ov_body)?;
    }

    // Merge & deduplicate query pairs (overlay overrides same keys).
    if !overlay.query().is_empty() {
        for (k, v) in overlay.query() {
            let _ = merged.set_query_param(k, v);
        }
        let _ = merged.dedup_query();
    }

    // Fragment override.
    if let Some(frag) = overlay.fragment() {
        let _ = merged.set_fragment(Some(frag));
    }

    Ok(merged)
}

/// RFC 3986 relative reference resolution against `base`:
/// - Full URI (`https://...`, `s3://...`, `arn:...`) -> parsed directly
/// - Scheme-relative (`//host/path`) -> inherits `base.scheme()`
/// - Fragment-only (`#frag`) -> updates fragment on `base`
/// - Query-only (`?a=1#frag`) -> updates query (+ optional fragment) on `base`
/// - Root-relative (`/new/path?q=1`) -> replaces path on `base`
/// - Relative (`../v2/model.gguf?rev=main`) -> resolves relative to `base`'s directory
pub fn resolve_uri_reference<U: BaseURI + ?Sized>(base: &U, reference: &str) -> Result<URI> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return base.to_uri();
    }

    // 1. Fragment-only (`#section`)
    if let Some(frag) = trimmed.strip_prefix('#') {
        let mut out = base.to_uri()?;
        let _ = out.set_fragment(Some(&percent_decode(frag)?));
        return Ok(out);
    }

    // 2. Query-only (`?k=v#frag`)
    if let Some(rest) = trimmed.strip_prefix('?') {
        let (q_part, frag_part) = match rest.split_once('#') {
            Some((q, f)) => (q, Some(percent_decode(f)?)),
            None => (rest, None),
        };
        let pairs = crate::uri::parse_query_pairs(q_part)?;
        let mut out = base.to_uri()?;
        let _ = out.set_query(pairs);
        let _ = out.set_fragment(frag_part.as_deref());
        return Ok(out);
    }

    // 3. Scheme-relative (`//other-host:8080/path?q=1`)
    if trimmed.starts_with("//") {
        let full = format!("{}:{trimmed}", base.scheme());
        return URI::parse(&full);
    }

    // 4. Full URI with an explicit valid scheme (`scheme:...`, excluding Windows drive `C:\...`)
    if !crate::uri::is_native_local_path(trimmed) {
        if let Some((cand_scheme, _)) = trimmed.split_once(':') {
            if crate::uri::is_valid_scheme(cand_scheme) && !cand_scheme.contains('/') {
                return URI::parse(trimmed);
            }
        }
    }

    // 5. Split relative path / query / fragment
    let (before_frag, frag_opt) = match trimmed.split_once('#') {
        Some((l, f)) => (l, Some(percent_decode(f)?)),
        None => (trimmed, None),
    };
    let (rel_path, query_opt) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(crate::uri::parse_query_pairs(q)?)),
        None => (before_frag, None),
    };

    let mut out = base.to_uri()?;
    let rel_slashed = rel_path.replace('\\', "/");

    if rel_slashed.starts_with('/') {
        let norm = encode_canonical_segments(&rel_slashed, out.scheme_kind() == Scheme::Local);
        out.set_path(&norm)?;
    } else if !rel_slashed.is_empty() {
        // RFC 3986: if base has no trailing slash, resolve relative to base's parent directory.
        if !out.has_trailing_slash() && !out.scheme_kind().is_urn() {
            let _ = out.pop_segment();
        }
        out.join_path_in_place(&rel_slashed)?;
    }

    if let Some(q) = query_opt {
        let _ = out.set_query(q);
    } else {
        let _ = out.clear_query();
    }
    let _ = out.set_fragment(frag_opt.as_deref());
    Ok(out)
}

/// Deterministic 64-char lowercase hex SHA-256 hash of `uri.canonical_string()`.
pub fn uri_hash_sha256<U: BaseURI + ?Sized>(uri: &U) -> String {
    let canonical = uri.canonical_string();
    let digest = Sha256::digest(canonical.as_bytes());
    hex::encode(digest)
}

/// Deterministic 16-char hex short hash prefix of `uri_hash_sha256`.
pub fn uri_hash_short<U: BaseURI + ?Sized>(uri: &U) -> String {
    uri_hash_sha256(uri)[..16].to_string()
}

/// Deterministic cross-platform 64-bit FNV-1a hash of `uri.canonical_string()`.
pub fn uri_hash_u64<U: BaseURI + ?Sized>(uri: &U) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in uri.canonical_string().as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Builds a content-addressed sharded relative `PathBuf` (e.g. `ab/cd/<sha256>`).
pub fn uri_shard_path<U: BaseURI + ?Sized>(uri: &U, levels: usize) -> PathBuf {
    let full = uri_hash_sha256(uri);
    let depth = levels.min(4);
    let mut pb = PathBuf::new();
    for i in 0..depth {
        pb.push(&full[i * 2..(i + 1) * 2]);
    }
    pb.push(&full);
    pb
}

/// Streams a resource via `BaseURI::read_stream` and computes its SHA-256 hex digest
/// without buffering the whole payload in RAM.
pub async fn uri_content_sha256<U: BaseURI + ?Sized>(
    uri: &U,
    config: &StreamBatchConfig,
) -> Result<String> {
    let mut stream = uri.read_stream(config).await?;
    let mut hasher = Sha256::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res?;
        hasher.update(&chunk);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_win_drive(seg: &str) -> bool {
    let b = seg.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}
