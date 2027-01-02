//! Shared generic path operations, trailing-slash & slash-deduplication normalization,
//! filename/stem/extension helpers, URI merging/relative resolution, and deterministic
//! SHA-256 / FNV-1a hashing backing `BaseURI`, `BaseURL`, and `BaseURN`.

use std::path::PathBuf;
use std::pin::Pin;

use futures_util::{Stream, StreamExt, stream};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::uri::{
    BaseURI, Scheme, StreamBatchConfig, URI, encode_canonical_segments, normalize_dot_segments,
    percent_decode, percent_encode_segment,
};

/// Type-erased async stream of `Result<URI>` items returned by [`BaseURI::ls`] and [`BaseURI::glob`].
pub type UriStream = Pin<Box<dyn Stream<Item = Result<URI>> + Send>>;

/// Generic lazy iterator yielding successive parent ancestors (`U`) of any `BaseURI`
/// (`URI`, `URL`, `URN`, `Lrl`, `Mrl`, `Arl`, `Lrn`, `Mrn`, `Arn`, `RfcUrn`, `IcebergUri`, ...),
/// stopping cleanly at the filesystem/scheme/namespace root.
#[derive(Debug, Clone)]
pub struct UriParents<U> {
    current: Option<U>,
}

impl<U> UriParents<U> {
    /// Creates a lazy ancestor iterator starting immediately above `uri` (first item is `uri.parent_uri()`).
    pub fn new(uri: U) -> Self {
        Self { current: Some(uri) }
    }
}

impl<U: BaseURI + Clone> Iterator for UriParents<U> {
    type Item = U;

    fn next(&mut self) -> Option<Self::Item> {
        let cur = self.current.as_ref()?;
        let parent = cur.parent_uri().ok().flatten()?;
        if parent.path() == cur.path() && parent.canonical_string() == cur.canonical_string() {
            self.current = None;
            return None;
        }
        self.current = Some(parent.clone());
        Some(parent)
    }
}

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

    // For colon-delimited RFC 8141 URNs (`urn:yggdryl:model:smollm2:135m`) without `/`,
    // pop the trailing `:segment` cleanly!
    if scheme == Scheme::Urn && !trimmed.contains('/') {
        let mut csegs: Vec<&str> = trimmed.split(':').filter(|s| !s.is_empty()).collect();
        if csegs.len() <= 1 {
            return None;
        }
        csegs.pop();
        return Some(format!("{prefix}{}", csegs.join(":")));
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

// =============================================================================
// Full Glob Engine (`*`, `**`, `?`, `[abc]`, `[!a-z]`, `{a,b}`) + Prefix Pushdown
// =============================================================================

/// Returns `true` if `s` contains any glob wildcard or brace metacharacter (`*`, `?`, `[`, `{`).
pub fn has_glob_meta(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '*' | '?' | '[' | '{'))
}

#[derive(Debug, Clone)]
enum GlobAtom {
    Star,
    AnyChar,
    Char(char),
    CharClass {
        negate: bool,
        ranges: Vec<(char, char)>,
    },
}

#[derive(Debug, Clone)]
enum SegPattern {
    DoubleStar,
    Literal(String),
    Wildcard(Vec<GlobAtom>),
}

/// Compiled multi-branch glob matcher supporting `*`, `**`, `?`, `[abc]`, `[!a-z]`, and `{a,b,c}`.
#[derive(Debug, Clone)]
pub struct GlobMatcher {
    branches: Vec<Vec<SegPattern>>,
    dir_only: bool,
}

impl GlobMatcher {
    /// Compiles a glob pattern (with brace expansion `{a,b}`) into an allocation-free matcher.
    pub fn compile(pattern: &str) -> Result<Self> {
        let slashed = pattern.trim().replace('\\', "/");
        let dir_only = slashed.ends_with('/');
        let clean = slashed
            .strip_prefix("./")
            .unwrap_or(&slashed)
            .trim_matches('/');
        let expanded = expand_braces(clean, 256)?;
        let mut branches = Vec::with_capacity(expanded.len());
        for branch in expanded {
            let mut segs = Vec::new();
            for raw_seg in branch.split('/').filter(|s| !s.is_empty() && *s != ".") {
                if raw_seg == "**" {
                    if !matches!(segs.last(), Some(SegPattern::DoubleStar)) {
                        segs.push(SegPattern::DoubleStar);
                    }
                } else if !has_glob_meta(raw_seg) {
                    segs.push(SegPattern::Literal(raw_seg.to_string()));
                } else {
                    segs.push(SegPattern::Wildcard(compile_segment_atoms(raw_seg)?));
                }
            }
            branches.push(segs);
        }
        Ok(Self { branches, dir_only })
    }

    /// Returns `true` if matching requires recursive traversal (`ls(true)`).
    pub fn needs_recursive(&self) -> bool {
        self.branches.iter().any(|b| {
            b.len() > 1 || b.iter().any(|s| matches!(s, SegPattern::DoubleStar))
        })
    }

    /// Tests a relative `/` path against this compiled glob pattern.
    pub fn is_match(&self, rel_path: &str) -> bool {
        self.matches_entry(rel_path, rel_path.ends_with('/'))
    }

    /// Tests a relative `/` path with explicit `is_dir` metadata against this compiled glob pattern.
    pub fn matches_entry(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let clean = rel_path.replace('\\', "/");
        let segs: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
        self.branches
            .iter()
            .any(|branch| match_seg_slice(branch, &segs))
    }
}

fn expand_braces(pattern: &str, max_branches: usize) -> Result<Vec<String>> {
    let mut results = Vec::new();
    let mut queue = vec![pattern.to_string()];
    while let Some(cur) = queue.pop() {
        if let Some((open_idx, close_idx, alts)) = find_first_brace_group(&cur) {
            let prefix = &cur[..open_idx];
            let suffix = &cur[close_idx + 1..];
            if results.len() + queue.len() + alts.len() > max_branches {
                return Err(Error::Config(format!(
                    "glob brace expansion exceeded {max_branches} branches in '{pattern}'"
                )));
            }
            for alt in alts.into_iter().rev() {
                queue.push(format!("{prefix}{alt}{suffix}"));
            }
        } else {
            results.push(cur);
        }
    }
    if results.is_empty() {
        results.push(String::new());
    }
    Ok(results)
}

fn find_first_brace_group(s: &str) -> Option<(usize, usize, Vec<&str>)> {
    let bytes = s.as_bytes();
    let mut in_bracket = false;
    let mut open_pos = None;
    let mut depth = 0usize;
    let mut commas = Vec::new();

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' if open_pos.is_none() => in_bracket = true,
            b']' if open_pos.is_none() => in_bracket = false,
            b'{' if !in_bracket => {
                if depth == 0 {
                    open_pos = Some(i);
                    commas.clear();
                }
                depth += 1;
            }
            b',' if depth == 1 => {
                commas.push(i);
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let start = open_pos?;
                    if commas.is_empty() {
                        // Treat literal `{foo}` without comma as literal text, look for later braces
                        open_pos = None;
                        continue;
                    }
                    let mut parts = Vec::with_capacity(commas.len() + 1);
                    let mut last = start + 1;
                    for c in commas {
                        parts.push(&s[last..c]);
                        last = c + 1;
                    }
                    parts.push(&s[last..i]);
                    return Some((start, i, parts));
                }
            }
            _ => {}
        }
    }
    None
}

fn compile_segment_atoms(seg: &str) -> Result<Vec<GlobAtom>> {
    let chars: Vec<char> = seg.chars().collect();
    let mut atoms = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if !matches!(atoms.last(), Some(GlobAtom::Star)) {
                    atoms.push(GlobAtom::Star);
                }
                i += 1;
            }
            '?' => {
                atoms.push(GlobAtom::AnyChar);
                i += 1;
            }
            '[' => {
                i += 1;
                let mut negate = false;
                if i < chars.len() && matches!(chars[i], '!' | '^') {
                    negate = true;
                    i += 1;
                }
                let mut ranges = Vec::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == ']' && !ranges.is_empty() {
                        closed = true;
                        i += 1;
                        break;
                    }
                    let lo = chars[i];
                    if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
                        let hi = chars[i + 2];
                        ranges.push((lo.min(hi), lo.max(hi)));
                        i += 3;
                    } else {
                        ranges.push((lo, lo));
                        i += 1;
                    }
                }
                if !closed {
                    return Err(Error::Config(format!(
                        "unclosed '[' character class in glob segment '{seg}'"
                    )));
                }
                atoms.push(GlobAtom::CharClass { negate, ranges });
            }
            '\\' if i + 1 < chars.len() => {
                atoms.push(GlobAtom::Char(chars[i + 1]));
                i += 2;
            }
            ch => {
                atoms.push(GlobAtom::Char(ch));
                i += 1;
            }
        }
    }
    Ok(atoms)
}

fn match_seg_slice(pats: &[SegPattern], segs: &[&str]) -> bool {
    let mut pi = 0usize;
    let mut si = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;

    while si < segs.len() {
        if pi < pats.len() {
            match &pats[pi] {
                SegPattern::DoubleStar => {
                    star_pi = Some(pi);
                    star_si = si;
                    pi += 1;
                    continue;
                }
                SegPattern::Literal(lit) if lit == segs[si] => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                SegPattern::Wildcard(atoms) if match_atoms(atoms, segs[si]) => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pats.len() && matches!(pats[pi], SegPattern::DoubleStar) {
        pi += 1;
    }
    pi == pats.len()
}

fn match_atoms(atoms: &[GlobAtom], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut ai = 0usize;
    let mut ci = 0usize;
    let mut star_ai: Option<usize> = None;
    let mut star_ci = 0usize;

    while ci < chars.len() {
        if ai < atoms.len() {
            match &atoms[ai] {
                GlobAtom::Star => {
                    star_ai = Some(ai);
                    star_ci = ci;
                    ai += 1;
                    continue;
                }
                GlobAtom::AnyChar => {
                    ai += 1;
                    ci += 1;
                    continue;
                }
                GlobAtom::Char(ch) if *ch == chars[ci] => {
                    ai += 1;
                    ci += 1;
                    continue;
                }
                GlobAtom::CharClass { negate, ranges } => {
                    let c = chars[ci];
                    let in_set = ranges.iter().any(|&(lo, hi)| c >= lo && c <= hi);
                    if in_set != *negate {
                        ai += 1;
                        ci += 1;
                        continue;
                    }
                }
                _ => {}
            }
        }
        if let Some(sa) = star_ai {
            star_ci += 1;
            ci = star_ci;
            ai = sa + 1;
        } else {
            return false;
        }
    }

    while ai < atoms.len() && matches!(atoms[ai], GlobAtom::Star) {
        ai += 1;
    }
    ai == atoms.len()
}

/// Executes a streamed `glob(pattern)` against `base`, pushing down any leading static
/// directory prefix into `effective_base.ls(needs_recursive)` so backends never scan
/// sibling directories outside the static prefix!
pub async fn glob_uri_stream<U: BaseURI + ?Sized>(base: &U, pattern: &str) -> Result<UriStream> {
    let slashed = pattern.trim().replace('\\', "/");
    let clean = slashed.strip_prefix("./").unwrap_or(&slashed).trim();
    if clean.is_empty() || clean == "." {
        return base.ls(false).await;
    }

    // Virtual `.zip#` archive globbing (Central-Directory-only, zero payload decompression!)
    if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(base)? {
        let matcher = GlobMatcher::compile(clean)?;
        let base_prefix = if zspec.entry_path.is_empty() {
            String::new()
        } else {
            format!("{}/", zspec.entry_path.trim_end_matches('/'))
        };
        let raw_stream = crate::compression::zip_list_entries(&zspec, true).await?;
        return Ok(Box::pin(stream::unfold(
            (raw_stream, base_prefix, matcher),
            |(mut src, pref, m)| async move {
                loop {
                    match src.next().await {
                        Some(Ok(item)) => {
                            let inner = item.effective_target_path();
                            let rel = if pref.is_empty() {
                                inner.as_str()
                            } else if let Some(r) = inner.strip_prefix(&pref) {
                                r
                            } else {
                                continue;
                            };
                            let is_dir = rel.ends_with('/');
                            if !rel.is_empty() && m.matches_entry(rel, is_dir) {
                                return Some((Ok(item), (src, pref, m)));
                            }
                        }
                        Some(Err(e)) => return Some((Err(e), (src, pref, m))),
                        None => return None,
                    }
                }
            },
        )));
    }

    let dir_only = clean.ends_with('/');
    let raw_segs: Vec<&str> = clean.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    // Extract static prefix segments before the first glob metacharacter!
    let first_meta = raw_segs
        .iter()
        .position(|s| has_glob_meta(s))
        .unwrap_or(raw_segs.len());

    let mut effective_base = base.to_uri()?;
    for seg in &raw_segs[..first_meta] {
        effective_base.join_path_in_place(seg)?;
    }

    // Exact path without wildcards: O(1) direct `ls(false)` lookup on `effective_base`!
    if first_meta == raw_segs.len() {
        if dir_only {
            effective_base.ensure_trailing_slash()?;
            let listing = effective_base.ls(false).await?;
            let target = effective_base.clone();
            return Ok(Box::pin(stream::unfold(
                (Some(listing), target),
                |(opt_stream, tgt)| async move {
                    let mut st = opt_stream?;
                    match st.next().await {
                        Some(Ok(_)) => Some((Ok(tgt.clone()), (None, tgt))),
                        Some(Err(e)) => Some((Err(e), (None, tgt))),
                        None => None,
                    }
                },
            )));
        }

        let target_no_slash = effective_base.clone().without_trailing_slash()?;
        let listing = target_no_slash.ls(false).await?;
        return Ok(Box::pin(stream::unfold(
            (Some(listing), target_no_slash),
            |(opt_stream, tgt)| async move {
                let mut st = opt_stream?;
                match st.next().await {
                    Some(Ok(first_item)) => {
                        let same = first_item
                            .clone()
                            .without_trailing_slash()
                            .map(|u| u == tgt)
                            .unwrap_or(false);
                        if same {
                            Some((Ok(first_item), (None, tgt)))
                        } else {
                            // `tgt` is an existing non-empty directory -> yield `tgt/` once
                            let dir_u = tgt.clone().with_trailing_slash().unwrap_or_else(|_| tgt.clone());
                            Some((Ok(dir_u), (None, tgt)))
                        }
                    }
                    Some(Err(e)) => Some((Err(e), (None, tgt))),
                    None => None,
                }
            },
        )));
    }

    let mut rem_pat = raw_segs[first_meta..].join("/");
    if dir_only {
        rem_pat.push('/');
    }
    let matcher = GlobMatcher::compile(&rem_pat)?;
    let needs_rec = matcher.needs_recursive();

    let base_clean = effective_base.clone().without_trailing_slash()?;
    let raw_stream = effective_base.ls(needs_rec).await?;

    Ok(Box::pin(stream::unfold(
        (raw_stream, base_clean, matcher),
        |(mut src, base_u, m)| async move {
            loop {
                match src.next().await {
                    Some(Ok(item)) => {
                        let is_dir = item.is_dir_like();
                        if let Some(rel) = item.relative_to(&base_u) {
                            if !rel.is_empty() && m.matches_entry(&rel, is_dir) {
                                return Some((Ok(item), (src, base_u, m)));
                            }
                        }
                    }
                    Some(Err(e)) => return Some((Err(e), (src, base_u, m))),
                    None => return None,
                }
            }
        },
    )))
}

/// Evaluates a full URI string containing inline glob wildcards (e.g.
/// `"file:///data/tables/**/*.parquet"`, `"mem://ns/logs/2027-*/part-*.jsonl"`,
/// `"s3://warehouse/sales/*.{csv,tsv}"`, `"bundle.zip#**/*.csv"`), automatically splitting
/// the static root URI from the glob suffix!
pub async fn glob_uri_pattern(raw_pattern_uri: &str) -> Result<UriStream> {
    let trimmed = raw_pattern_uri.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("empty glob URI pattern".to_string()));
    }
    // Inline `.zip#<glob_pattern>` (e.g. `"C:/data/bundle.zip#tables/**/*.csv"`)!
    if let Some((before_hash, frag_pat)) = trimmed.split_once('#') {
        if !has_glob_meta(before_hash) && has_glob_meta(frag_pat) {
            let mut zip_root = URI::parse(before_hash)?;
            zip_root.set_fragment(Some(""))?;
            return glob_uri_stream(&zip_root, frag_pat).await;
        }
    }
    if !has_glob_meta(trimmed) {
        let uri = URI::parse(trimmed)?;
        return glob_uri_stream(&uri, ".").await;
    }

    // Split before the first wildcard segment while preserving scheme + authority!
    let slashed = trimmed.replace('\\', "/");
    if let Some(scheme_pos) = slashed.find("://") {
        let after_auth_start = scheme_pos + 3;
        if let Some(path_rel_pos) = slashed[after_auth_start..].find('/') {
            let path_start = after_auth_start + path_rel_pos;
            let origin = &slashed[..path_start];
            let full_path = &slashed[path_start..];
            let dir_only = full_path.ends_with('/');
            let segs: Vec<&str> = full_path.split('/').filter(|s| !s.is_empty()).collect();
            let first_meta = segs
                .iter()
                .position(|s| has_glob_meta(s))
                .unwrap_or(segs.len());
            let static_path = if first_meta == 0 {
                "/".to_string()
            } else {
                format!("/{}", segs[..first_meta].join("/"))
            };
            let base_uri = URI::parse(&format!("{origin}{static_path}"))?;
            let mut rem = segs[first_meta..].join("/");
            if dir_only && !rem.is_empty() {
                rem.push('/');
            }
            return base_uri.glob(&rem).await;
        }
    }

    // Local filesystem path with wildcards (e.g. `C:/tmp/data/**/*.parquet` or `./data/*.csv`)
    let dir_only = slashed.ends_with('/');
    let has_leading_slash = slashed.starts_with('/');
    let segs: Vec<&str> = slashed.split('/').filter(|s| !s.is_empty()).collect();
    let first_meta = segs
        .iter()
        .position(|s| has_glob_meta(s))
        .unwrap_or(segs.len());
    let static_base = if first_meta == 0 {
        if has_leading_slash {
            "/".to_string()
        } else {
            ".".to_string()
        }
    } else if has_leading_slash {
        format!("/{}", segs[..first_meta].join("/"))
    } else {
        segs[..first_meta].join("/")
    };
    let base_uri = URI::parse(&static_base)?;
    let mut rem = segs[first_meta..].join("/");
    if dir_only && !rem.is_empty() {
        rem.push('/');
    }
    base_uri.glob(&rem).await
}
