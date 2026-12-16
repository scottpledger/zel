//! `IndexRegistry`: registries laid out as `modules/<name>/<version>/{MODULE.bazel,source.json}`,
//! `modules/<name>/metadata.json` and `bazel_registry.json`. Supports `file://` and `http(s)://`.

use crate::hash::sha256_hex;
use crate::json::Json;
use crate::model::*;
use crate::version::Version;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// Result of recording registry file hashes: url -> sha256 (`None` if the file did not exist).
pub type FileHashes = BTreeMap<String, Option<String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownHashesMode {
    /// No lockfile information: just fetch and record.
    Ignore,
    /// Lockfile hashes are used to verify fetched files; new files may be fetched (lockfile update).
    UseAndUpdate,
    /// Strict: every file must be recorded in the lockfile (`--lockfile_mode=error`).
    Enforce,
}

pub struct Registry {
    url: String,
    /// The registry URL exactly as configured (error messages print it unnormalised).
    orig_url: String,
    local_dir: Option<PathBuf>,
    mirrors: Vec<String>,
    known: Option<FileHashes>,
    mode: KnownHashesMode,
    registry_json: Mutex<Option<Option<Json>>>,
    pub timeout_secs: u64,
    /// Repository cache consulted (by lockfile hash) before touching the network, and fed after downloads.
    repo_cache: Option<crate::download::RepositoryCache>,
    vendor_dir: Option<PathBuf>,
    rewriter: Option<crate::download::UrlRewriter>,
}

/// Computes `<vendor_dir>/_registries/<lowercase-host>/<decoded-path>` for an http(s) registry URL,
/// matching Bazel's `IndexRegistry.getVendoredPath` / `VendorManager.vendorRegistryFiles` while
/// confining decoded paths beneath `<vendor_dir>/_registries/<lowercase-host>`.
pub fn vendored_registry_path(vendor_dir: &std::path::Path, url: &str) -> Option<PathBuf> {
    if url.starts_with("file:") || !url.contains("://") {
        return None;
    }
    let rel = crate::session::registry_vendor_rel_path(url)?;
    if rel.is_absolute()
        || !rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let registries_dir = vendor_dir.join("_registries");
    let full = registries_dir.join(&rel);
    if !full.starts_with(&registries_dir) {
        return None;
    }
    Some(full)
}

pub fn sha256_hex_to_sri(h: &str) -> String {
    format!(
        "sha256-{}",
        crate::hash::base64_encode(&crate::hash::from_hex(h).unwrap_or_default())
    )
}

fn join_url(base: &str, segs: &[&str]) -> String {
    let mut u = base.to_string();
    for s in segs {
        if !u.ends_with('/') && !s.starts_with('/') {
            u.push('/');
        }
        u.push_str(s);
    }
    u
}

fn construct_url(base: &str, segments: &[&str]) -> String {
    let mut url = base.to_string();
    for segment in segments {
        if !url.is_empty() && !url.ends_with('/') && !segment.starts_with('/') {
            url.push('/');
        }
        url.push_str(segment);
    }
    url
}

pub fn file_url_to_path(url: &str) -> Result<PathBuf, String> {
    let rest = url
        .strip_prefix("file://")
        .ok_or_else(|| format!("not a file URL: {url}"))?;
    // file://host/path is not supported; accept file:///path and file://localhost/path.
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return Err(format!(
            "Local registry URL must have an absolute path -- did you mean to use file:///foo/bar or file:///c:/foo/bar for Windows? ({url})"
        ));
    }
    let decoded = percent_decode(path);
    #[cfg(windows)]
    let decoded = {
        let b = decoded.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            decoded[1..].to_string()
        } else {
            decoded
        }
    };
    Ok(PathBuf::from(decoded))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len() + 1
            && s.is_char_boundary(i + 1)
            && s.is_char_boundary(i + 3.min(b.len()))
            && i + 3 <= b.len()
        {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Clone, Default)]
struct RegistryAuthCtx {
    helpers: Vec<(String, std::path::PathBuf)>,
    client_env: std::collections::BTreeMap<String, String>,
    // Reuse trust roots only within one resolution so later commands reload system trust.
    tls_config: Option<std::sync::Arc<std::sync::OnceLock<ureq::tls::TlsConfig>>>,
    /// `--http_timeout_scaling` / `--http_connector_retry_max_timeout`.
    tuning: crate::download::DownloadTuning,
}

thread_local! {
    static REGISTRY_AUTH: std::cell::RefCell<RegistryAuthCtx> = std::cell::RefCell::new(RegistryAuthCtx::default());
}

pub(crate) struct RegistryAuthGuard(RegistryAuthCtx);

impl Drop for RegistryAuthGuard {
    fn drop(&mut self) {
        REGISTRY_AUTH.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
    }
}

pub(crate) fn push_auth_context(
    helpers: Vec<(String, std::path::PathBuf)>,
    client_env: std::collections::BTreeMap<String, String>,
    tuning: crate::download::DownloadTuning,
) -> RegistryAuthGuard {
    let prev = REGISTRY_AUTH.with(|c| {
        let mut r = c.borrow_mut();
        let prev = r.clone();
        *r = RegistryAuthCtx {
            helpers,
            client_env,
            tls_config: Some(std::sync::Arc::new(std::sync::OnceLock::new())),
            tuning,
        };
        prev
    });
    RegistryAuthGuard(prev)
}

#[allow(clippy::type_complexity)]
static URL_CACHE: std::sync::Mutex<
    Option<std::collections::HashMap<String, Result<Option<Vec<u8>>, String>>>,
> = std::sync::Mutex::new(None);

static RECORDED_FETCHES: std::sync::Mutex<Vec<(String, bool)>> = std::sync::Mutex::new(Vec::new());

/// Drains HTTP/HTTPS download outcomes recorded since the last call, for BEP `Fetch` reporting.
pub fn take_recorded_fetches() -> Vec<(String, bool)> {
    std::mem::take(&mut *RECORDED_FETCHES.lock().unwrap())
}

/// Fetches raw bytes from `url`; `Ok(None)` means "not found".
pub fn fetch_url(url: &str, timeout_secs: u64) -> Result<Option<Vec<u8>>, String> {
    fetch_url_ext(url, timeout_secs, true)
}

fn fetch_url_ext(url: &str, timeout_secs: u64, cacheable: bool) -> Result<Option<Vec<u8>>, String> {
    // Local file:// registries are never cached so edits on disk take effect immediately.
    if url.starts_with("file://") {
        return fetch_url_uncached(url, timeout_secs, &RegistryAuthCtx::default());
    }
    let is_http = url.starts_with("http://") || url.starts_with("https://");
    let ctx = REGISTRY_AUTH.with(|c| c.borrow().clone());
    let auth_hdrs = if is_http {
        crate::netrc::resolve_auth_headers(url, &ctx.helpers, &ctx.client_env)?
    } else {
        Vec::new()
    };
    let cache_key = if auth_hdrs.is_empty() {
        url.to_string()
    } else {
        format!("{url}\0{auth_hdrs:?}")
    };
    if cacheable {
        let mut guard = URL_CACHE.lock().unwrap();
        let cache = guard.get_or_insert_with(std::collections::HashMap::new);
        if let Some(res) = cache.get(&cache_key) {
            return res.clone();
        }
    }
    let res = fetch_url_uncached(url, timeout_secs, &ctx);
    if is_http {
        RECORDED_FETCHES
            .lock()
            .unwrap()
            .push((url.to_string(), matches!(res, Ok(Some(_)))));
    }
    if cacheable && res.is_ok() {
        let mut guard = URL_CACHE.lock().unwrap();
        let cache = guard.get_or_insert_with(std::collections::HashMap::new);
        cache.insert(cache_key, res.clone());
    }
    res
}

fn fetch_url_uncached(
    url: &str,
    timeout_secs: u64,
    ctx: &RegistryAuthCtx,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(rest) = url.strip_prefix("file://") {
        {
            let auth = rest.split('/').next().unwrap_or("");
            if !auth.is_empty() && auth != "localhost" {
                let base_url = if let Some(idx) = url.find("/modules/") {
                    &url[..idx]
                } else {
                    url
                };
                return Err(format!("Error accessing registry {base_url}/: Failed to fetch registry file {url}: Unsupported non-local file URL"));
            }
        }
        let p = file_url_to_path(url)?;
        return match std::fs::read(&p) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("Failed to fetch registry file {url}: {e}")),
        };
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return fetch_http_with_retries(url, timeout_secs, ctx);
    }
    Err(format!("Unsupported registry URL scheme: {url}"))
}

/// Number of attempts per URL; Bazel's `HttpConnector.MAX_ATTEMPTS` (overridable like
/// `--http_connector_attempts`).
static HTTP_ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(8);

/// Sets `--http_connector_attempts` (0 keeps the default of 8).
pub fn set_http_connector_attempts(n: u32) {
    HTTP_ATTEMPTS.store(
        if n > 0 { n } else { 8 },
        std::sync::atomic::Ordering::Relaxed,
    );
}

const REGISTRY_MAX_REDIRECTS: usize = 40;

/// Hop-by-hop native HTTP/HTTPS GET re-evaluating `ProxyHelper` (`resolve_proxy_url`) and
/// per-URI credentials on every redirect hop (`HttpConnector.connect`).
fn native_http_get_once(
    start_url: &str,
    connect_timeout_ms: u64,
    max_time: u64,
    ctx: &RegistryAuthCtx,
) -> Result<Option<Vec<u8>>, (bool, String)> {
    let mut current = crate::download::Url::parse(start_url).map_err(|e| (false, e))?;
    let mut current_url_str = start_url.to_string();
    let mut visited = vec![current.to_url_string()];
    let scale = ctx.tuning.timeout_scaling();
    let scaled = |d: std::time::Duration| {
        if scale == 1.0 {
            d
        } else {
            std::time::Duration::try_from_secs_f64(d.as_secs_f64() * scale).unwrap_or(d)
        }
    };
    let cap = ctx.tuning.http_connector_retry_max_timeout;
    let mut connect_timeout = scaled(std::time::Duration::from_millis(connect_timeout_ms));
    if !cap.is_zero() {
        connect_timeout = connect_timeout.min(cap);
    }
    let io_timeout = scaled(std::time::Duration::from_secs(max_time));
    for _ in 0..=REGISTRY_MAX_REDIRECTS {
        let auth_for =
            |u: &crate::download::Url, u_str: &str| -> Result<Vec<(String, String)>, String> {
                let helper_hdrs = crate::netrc::resolve_credential_helper_headers(
                    u_str,
                    &ctx.helpers,
                    &ctx.client_env,
                )?;
                Ok(if let Some(hdrs) = helper_hdrs {
                    hdrs
                } else if let Some(ui_hdr) = u.basic_auth_header_for_userinfo() {
                    vec![ui_hdr]
                } else {
                    crate::netrc::resolve_netrc_headers(u_str, &ctx.client_env)
                })
            };
        let auth_hdrs = auth_for(&current, &current_url_str).map_err(|e| (false, e))?;
        let hop_to = |u: &crate::download::Url, hdrs: &[(String, String)]| {
            crate::download::native_http_get_single_hop(
                u,
                hdrs,
                &ctx.client_env,
                connect_timeout,
                io_timeout,
                Some(io_timeout),
                ctx.tls_config.as_deref(),
            )
        };
        let hop = |hdrs: &[(String, String)]| hop_to(&current, hdrs);
        let resp = match hop(&auth_hdrs) {
            Ok(r) => r,
            // A body that broke off mid-transfer is continued with a `Range` request when the
            // server supports it (`RetryingInputStream`).
            Err(e) if e.partial.is_some() => {
                let cfg = crate::download::ResumeConfig {
                    retries: 2,
                    retry_wait: std::time::Duration::from_millis(100),
                    retry_max_timeout: ctx.tuning.http_connector_retry_max_timeout,
                };
                crate::download::reset_resume_failures();
                crate::download::resume_partial(&cfg, 0, None, e, &mut |extra, _| {
                    // Continuations follow redirects too, re-resolving credentials per hop and
                    // keeping the Range/If-Range headers.
                    let mut u = current.clone();
                    let mut u_str = current_url_str.clone();
                    let mut seen = vec![u.to_url_string()];
                    for _ in 0..=REGISTRY_MAX_REDIRECTS {
                        let mut hdrs =
                            auth_for(&u, &u_str).map_err(|m| crate::download::fe(m, false))?;
                        hdrs.extend(extra.iter().cloned());
                        let r = hop_to(&u, &hdrs)?;
                        if !matches!(r.code, 301 | 302 | 303 | 307 | 308) {
                            return Ok(r);
                        }
                        let loc = r
                            .headers
                            .iter()
                            .rev()
                            .find(|(k, _)| k == "location")
                            .map(|(_, v)| v.clone())
                            .filter(|v| !v.is_empty())
                            .ok_or_else(|| {
                                crate::download::fe("Redirect without Location header", false)
                            })?;
                        let next = u.join(&loc).map_err(|m| crate::download::fe(m, false))?;
                        if !matches!(next.scheme.as_str(), "http" | "https") {
                            return Err(crate::download::fe(format!("Bad Location: {loc}"), false));
                        }
                        let next_str = next.to_url_string();
                        if seen.contains(&next_str) {
                            return Err(crate::download::fe("Redirect loop detected", false));
                        }
                        seen.push(next_str.clone());
                        u_str = next_str;
                        u = next;
                    }
                    Err(crate::download::fe("Redirect loop detected", false))
                })
                .map_err(|e| (e.retryable, e.msg))?
            }
            Err(e) => return Err((e.retryable, e.msg)),
        };
        let code = u32::from(resp.code);
        if matches!(resp.code, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers
                .iter()
                .rev()
                .find(|(k, _)| k == "location")
                .map(|(_, v)| v.clone())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (false, format!("Redirect {code} without Location header")))?;
            let next = current.join(&loc).map_err(|e| (false, e))?;
            if !matches!(next.scheme.as_str(), "http" | "https") {
                return Err((false, format!("Bad Location: {loc}")));
            }
            let next_str = next.to_url_string();
            if visited.contains(&next_str) {
                return Err((false, "Redirect loop detected".to_string()));
            }
            visited.push(next_str.clone());
            current_url_str = next_str;
            current = next;
            continue;
        }
        return match code {
            200 | 206 => Ok(Some(resp.body)),
            404 => Ok(None),
            401 => Err((false, "GET returned 401 Unauthorized".to_string())),
            // HttpConnector: 403, 408, 429 and 5xx other than 501/505 are retried; other 4xx (including 410) are permanent.
            403 | 408 | 429 => Err((true, format!("HTTP status {code}"))),
            c if c < 500 || c == 501 || c == 505 => Err((false, format!("HTTP status {c}"))),
            c => Err((true, format!("HTTP status {c}"))),
        };
    }
    Err((false, "Redirect loop detected".to_string()))
}

/// Port of `HttpConnector.connect`'s retry loop: up to `HTTP_ATTEMPTS` attempts, exponential backoff
/// (`100ms << retries`, jittered 0.75..1.25) between failures, connect timeout doubling from 1s to 10s on
/// timeouts.
fn fetch_http_with_retries(
    url: &str,
    max_time: u64,
    ctx: &RegistryAuthCtx,
) -> Result<Option<Vec<u8>>, String> {
    let attempts = HTTP_ATTEMPTS.load(std::sync::atomic::Ordering::Relaxed);
    let mut connect_ms: u64 = 1000;
    let mut retries: u32 = 0;
    loop {
        match native_http_get_once(url, connect_ms, max_time.max(20), ctx) {
            Ok(r) => return Ok(r),
            Err((retryable, msg)) => {
                let base_url = if let Some(idx) = url.find("/modules/") {
                    &url[..idx]
                } else {
                    url
                };
                let fail = |m: &str| {
                    if m.starts_with("HTTP status") {
                        format!("Failed to fetch registry file {url}: {m}")
                    } else {
                        format!("Error accessing registry {base_url}/: Failed to fetch registry file {url}: {m}")
                    }
                };
                if !retryable {
                    return Err(fail(&msg));
                }
                let timed_out = msg == "connect timed out";
                retries += 1;
                if retries >= attempts {
                    return Err(fail(&msg));
                }
                if timed_out {
                    connect_ms = (connect_ms * 2).min(10_000);
                } else {
                    let raw = (100u64 << (retries - 1).min(20)) as f64;
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0);
                    let jitter = 0.75 + (nanos % 1000) as f64 / 2000.0;
                    let mut wait = std::time::Duration::from_millis((jitter * raw) as u64);
                    let cap = ctx.tuning.http_connector_retry_max_timeout;
                    if !cap.is_zero() {
                        wait = wait.min(cap);
                    }
                    std::thread::sleep(wait);
                }
            }
        }
    }
}

thread_local! {
    static REGISTRY_WARNINGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Warnings produced while reading registry files since the last call.
pub fn take_registry_warnings() -> Vec<String> {
    REGISTRY_WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

/// Mirrors `java.net.URI`'s parser far enough to produce its `URISyntaxException` reasons.
/// Returns `(scheme, has_path)` where `has_path` is `false` for opaque URIs (`URI.getPath() == null`).
fn java_uri_parse(input: &str) -> Result<(Option<String>, bool), String> {
    let b = input.as_bytes();
    let n = b.len();
    let illegal = |c: char| {
        c.is_ascii_control()
            || matches!(
                c,
                ' ' | '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}'
            )
    };
    let check = |from: usize, to: usize, what: &str, extra_ok: &str| -> Result<(), String> {
        let mut i = from;
        while i < to {
            let c = input[i..].chars().next().unwrap();
            if c == '%' {
                if !(b.get(i + 1).is_some_and(|x| x.is_ascii_hexdigit())
                    && b.get(i + 2).is_some_and(|x| x.is_ascii_hexdigit()))
                {
                    return Err(format!("Malformed escape pair at index {i}"));
                }
                i += 3;
                continue;
            }
            if (illegal(c) && !extra_ok.contains(c)) || c == '\u{7f}' {
                return Err(format!("Illegal character in {what} at index {i}"));
            }
            i += c.len_utf8();
        }
        Ok(())
    };
    let scan_to = |from: usize, stops: &str| -> usize {
        input[from..]
            .find(|c| stops.contains(c))
            .map(|x| x + from)
            .unwrap_or(n)
    };
    // Scheme?
    let p = scan_to(0, "/?#:");
    let (scheme, mut p) = if p < n && b[p] == b':' {
        if p == 0 {
            return Err("Expected scheme name at index 0".into());
        }
        if !b[0].is_ascii_alphabetic() {
            return Err("Illegal character in scheme name at index 0".into());
        }
        if let Some(i) =
            (1..p).find(|&i| !(b[i].is_ascii_alphanumeric() || matches!(b[i], b'+' | b'-' | b'.')))
        {
            return Err(format!("Illegal character in scheme name at index {i}"));
        }
        (Some(input[..p].to_string()), p + 1)
    } else {
        (None, 0)
    };
    if scheme.is_some() && !(p < n && b[p] == b'/') {
        // Opaque URI.
        let q = scan_to(p, "#");
        if q <= p {
            return Err(format!("Expected scheme-specific part at index {p}"));
        }
        check(p, q, "opaque part", "")?;
        return Ok((scheme, false));
    }
    // Hierarchical: [//authority][path][?query][#fragment].
    if input[p..].starts_with("//") {
        p += 2;
        let q = scan_to(p, "/?#");
        if input[p..q].starts_with('[') && !input[p..q].contains(']') {
            return Err(format!(
                "Expected closing bracket for IPv6 address at index {q}"
            ));
        }
        check(p, q, "authority", "")?;
        p = q;
    }
    let q = scan_to(p, "?#");
    check(p, q, "path", "")?;
    p = q;
    if p < n && b[p] == b'?' {
        let q = scan_to(p + 1, "#");
        check(p + 1, q, "query", "")?;
        p = q;
    }
    if p < n && b[p] == b'#' {
        check(p + 1, n, "fragment", "")?;
    }
    Ok((scheme, true))
}

/// `RegistryFactoryImpl.getRegistryWithUrl`'s validation. The error is a `URISyntaxException`
/// message (`<reason>: <input>`), without the `Invalid registry URL: ` prefix.
pub fn validate_registry_url(url: &str) -> Result<(), String> {
    let (scheme, has_path) = java_uri_parse(url).map_err(|r| format!("{r}: {url}"))?;
    let Some(scheme) = scheme else {
        return Err(format!("Registry URL has no scheme -- supported schemes are: http://, https:// and file://: {url}"));
    };
    if !has_path {
        return Err(format!("Registry URL path is not valid -- did you mean to use file:///foo/bar or file:///c:/foo/bar for Windows?: {url}"));
    }
    match scheme.as_str() {
        "http" | "https" | "file" => Ok(()),
        _ => Err(format!("Unrecognized registry URL protocol: {url}")),
    }
}

impl Registry {
    pub fn new(url: &str) -> Result<Self, String> {
        validate_registry_url(url).map_err(|e| format!("Invalid registry URL: {url}: {e}"))?;
        let orig_url = url.to_string();
        let url = url.trim_end_matches('/').to_string();
        let mut local_dir = None;
        if url.starts_with("file:") {
            if !url.starts_with("file://") {
                return Err(format!("Invalid registry URL: {url}: Registry URL path is not valid -- did you mean to use file:///foo/bar or file:///c:/foo/bar for Windows?: {url}"));
            }
            // `file://host/path` (a non-local authority) is rejected when the registry file is opened.
            if let Some(auth) = url["file://".len()..]
                .split('/')
                .next()
                .filter(|a| !a.is_empty() && *a != "localhost")
            {
                let _ = auth;
            } else {
                local_dir = Some(file_url_to_path(&url)?);
            }
        }
        Ok(Self {
            url,
            orig_url,
            local_dir,
            mirrors: vec![],
            known: None,
            mode: KnownHashesMode::Ignore,
            registry_json: Mutex::new(None),
            timeout_secs: 3,
            repo_cache: None,
            vendor_dir: None,
            rewriter: None,
        })
    }

    pub fn is_file_registry(&self) -> bool {
        self.local_dir.is_some() || self.url.starts_with("file://")
    }

    pub fn with_known_hashes(mut self, known: FileHashes, mode: KnownHashesMode) -> Self {
        self.known = Some(known);
        // Bazel explicitly sets KnownFileHashesMode.IGNORE for file:// registries.
        self.mode = if self.is_file_registry() {
            KnownHashesMode::Ignore
        } else {
            mode
        };
        self
    }

    pub fn with_repo_cache(mut self, root: Option<PathBuf>) -> Self {
        self.repo_cache = root.map(crate::download::RepositoryCache::new);
        self
    }

    pub fn with_vendor_dir(mut self, vendor_dir: Option<PathBuf>) -> Self {
        self.vendor_dir = vendor_dir;
        self
    }

    pub fn with_rewriter(mut self, rewriter: Option<crate::download::UrlRewriter>) -> Self {
        self.rewriter = rewriter;
        self
    }

    pub fn with_mirrors(mut self, m: Vec<String>) -> Self {
        self.mirrors = m;
        self
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// `fetch_url` with URL rewriter support and registry prefix restored to the configured URL.
    fn fetch_ex(&self, url: &str, cacheable: bool) -> Result<Option<Vec<u8>>, String> {
        let candidates = if (url.starts_with("http://") || url.starts_with("https://"))
            && self.rewriter.is_some()
        {
            let amended = self.rewriter.as_ref().unwrap().amend(&[url.to_string()]);
            if amended.is_empty() {
                return Err(format!(
                    "Error accessing registry {}: URL {url} blocked by downloader config",
                    self.orig_url
                ));
            }
            amended
        } else {
            vec![url.to_string()]
        };
        let mut last_err = None;
        for cand in &candidates {
            match fetch_url_ext(cand, self.timeout_secs, cacheable) {
                Ok(res) => return Ok(res),
                Err(e) => {
                    let generic = format!("Error accessing registry {}/:", self.url);
                    let mapped = match e.strip_prefix(&generic) {
                        Some(rest) => format!("Error accessing registry {}:{rest}", self.orig_url),
                        None => e,
                    };
                    last_err = Some(mapped);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| format!("Failed to fetch registry file {url}")))
    }

    pub fn module_file_url(&self, key: &ModuleKey) -> String {
        join_url(
            &self.url,
            &[
                "modules",
                &key.name,
                &key.version.to_string(),
                "MODULE.bazel",
            ],
        )
    }

    /// Fetches a file; verifies/records its hash when `use_checksum`.
    fn grab(
        &self,
        url: &str,
        use_checksum: bool,
        hashes: &mut FileHashes,
    ) -> Result<Option<Vec<u8>>, String> {
        let is_file = self.is_file_registry() || url.starts_with("file://");
        if is_file || self.mode == KnownHashesMode::Ignore {
            let content = self.fetch_ex(url, false)?;
            if use_checksum {
                match &content {
                    Some(c) => {
                        hashes.insert(url.to_string(), Some(sha256_hex(c)));
                    }
                    None => {
                        hashes.insert(url.to_string(), None);
                    }
                }
            }
            return Ok(content);
        }
        let mut expected: Option<String> = None;
        if use_checksum && self.mode != KnownHashesMode::Ignore {
            match self.known.as_ref().and_then(|k| k.get(url)) {
                None => {
                    if self.mode == KnownHashesMode::Enforce {
                        return Err(format!(
                            "Missing checksum for registry file {url} not permitted with --lockfile_mode=error. Please run `bazel mod deps --lockfile_mode=update` to update your lockfile."
                        ));
                    }
                }
                Some(None) => {
                    // Previously not found: treated as not found without hitting the registry.
                    hashes.insert(url.to_string(), None);
                    return Ok(None);
                }
                Some(Some(h)) => {
                    expected = Some(h.clone());
                    // Vendored registry files take precedence when their checksum matches.
                    if let Some(vd) = &self.vendor_dir {
                        if let Some(vp) = vendored_registry_path(vd, url) {
                            if let Ok(c) = std::fs::read(&vp) {
                                if sha256_hex(&c) == *h {
                                    hashes.insert(url.to_string(), Some(h.clone()));
                                    return Ok(Some(c));
                                }
                            }
                        }
                    }
                    // Lockfile-first: a file whose hash the lockfile records is served from the
                    // repository cache without any registry access (Bazel's DownloadManager).
                    if let (Some(rc), Ok(ck)) =
                        (&self.repo_cache, crate::hash::Checksum::sha256_hex(h))
                    {
                        if let Ok(Some(f)) = rc.get(&ck, "") {
                            if let Ok(c) = std::fs::read(&f) {
                                let actual = sha256_hex(&c);
                                if actual == *h {
                                    hashes.insert(url.to_string(), Some(h.clone()));
                                    return Ok(Some(c));
                                }
                            }
                        }
                    }
                }
            }
        }
        let cacheable = use_checksum && self.mode != KnownHashesMode::Ignore;
        let content = self.fetch_ex(url, cacheable)?;
        if use_checksum {
            match &content {
                Some(c) => {
                    let h = sha256_hex(c);
                    if let Some(e) = expected {
                        if e != h {
                            return Err(format!(
                                "Failed to fetch registry file {url}: Checksum was {h} but wanted {e}"
                            ));
                        }
                    }
                    if let Some(rc) = &self.repo_cache {
                        if let Ok(ck) = crate::hash::Checksum::sha256_hex(&h) {
                            let _ = rc.put(&ck, c, "");
                        }
                    }
                    hashes.insert(url.to_string(), Some(h));
                }
                None => {
                    hashes.insert(url.to_string(), None);
                }
            }
        }
        Ok(content)
    }

    fn grab_text(
        &self,
        url: &str,
        use_checksum: bool,
        hashes: &mut FileHashes,
    ) -> Result<Option<String>, String> {
        Ok(self
            .grab(url, use_checksum, hashes)?
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    }

    /// Returns the MODULE.bazel content of `key`, or `None` if the registry doesn't have it.
    pub fn get_module_file(
        &self,
        key: &ModuleKey,
        hashes: &mut FileHashes,
    ) -> Result<Option<String>, String> {
        let url = self.module_file_url(key);
        self.grab_text(&url, true, hashes)
    }

    fn bazel_registry_json(&self, hashes: &mut FileHashes) -> Result<Option<Json>, String> {
        if let Some(c) = self.registry_json.lock().unwrap().clone() {
            return Ok(c);
        }
        let url = join_url(&self.url, &["bazel_registry.json"]);
        let txt = self.grab_text(&url, true, hashes)?;
        let parsed = match txt {
            Some(t) if !t.trim().is_empty() => Some(
                Json::parse(&t).map_err(|e| format!("Unable to parse json at url {url}: {e}"))?,
            ),
            _ => None,
        };
        *self.registry_json.lock().unwrap() = Some(parsed.clone());
        Ok(parsed)
    }

    /// Builds the `RepoSpec` for `key` from `source.json`; failures read
    /// `Unable to get module repo spec for <key> from registry: <cause>` (`RepoSpecFunction`).
    pub fn get_repo_spec(
        &self,
        key: &ModuleKey,
        module_file_hashes: &FileHashes,
        hashes: &mut FileHashes,
    ) -> Result<RepoSpec, String> {
        self.get_repo_spec_inner(key, module_file_hashes, hashes)
            .map_err(|e| {
                if e.starts_with("Unable to get module repo spec") {
                    e
                } else {
                    format!("Unable to get module repo spec for {key} from registry: {e}")
                }
            })
    }

    fn get_repo_spec_inner(
        &self,
        key: &ModuleKey,
        module_file_hashes: &FileHashes,
        hashes: &mut FileHashes,
    ) -> Result<RepoSpec, String> {
        let json_url = join_url(
            &self.url,
            &[
                "modules",
                &key.name,
                &key.version.to_string(),
                "source.json",
            ],
        );
        let txt = self.grab_text(&json_url, true, hashes)?.ok_or_else(|| {
            format!(
                "Module {key}'s source.json not found in registry {}",
                self.url
            )
        })?;
        let sj = Json::parse(&txt)
            .map_err(|e| format!("Unable to parse json at url {json_url}: {e}"))?;
        let ty = sj.get("type").and_then(|t| t.as_str()).unwrap_or("archive");
        let s = |k: &str| sj.get(k).and_then(|v| v.as_str()).map(String::from);
        let module_file_url = self.module_file_url(key);
        let module_file_sri = module_file_hashes
            .get(&module_file_url)
            .or_else(|| hashes.get(&module_file_url))
            .cloned()
            .flatten()
            .map(|h| sha256_hex_to_sri(&h))
            .unwrap_or_default();
        let patches_of = |sj: &Json| -> Result<Vec<(String, AttrVal)>, String> {
            let mut out = vec![];
            if let Some(Json::Obj(p)) = sj.get("patches") {
                for (name, integ) in p {
                    let i = integ.as_str().unwrap_or("");
                    if i.trim().is_empty() {
                        return Err(format!("Unable to get module repo spec for {key} from registry: Missing integrity for patch {name} of module {key}"));
                    }
                    out.push((
                        join_url(
                            &self.url,
                            &[
                                "modules",
                                &key.name,
                                &key.version.to_string(),
                                "patches",
                                name,
                            ],
                        ),
                        AttrVal::Str(i.to_string()),
                    ));
                }
            }
            Ok(out)
        };
        match ty {
            "archive" => {
                let url = s("url").ok_or_else(|| format!("Missing source URL for module {key}"))?;
                let integrity = s("integrity").filter(|i| !i.trim().is_empty()).ok_or_else(|| format!("Unable to get module repo spec for {key} from registry: Missing integrity for module {key}"))?;
                let reg_json = self.bazel_registry_json(hashes)?;
                let mut all_mirrors: Vec<String> = self.mirrors.clone();
                if let Some(Json::Arr(ms)) = reg_json.as_ref().and_then(|j| j.get("mirrors")) {
                    for m in ms {
                        if let Some(m) = m.as_str() {
                            if !all_mirrors.iter().any(|x| x == m) {
                                all_mirrors.push(m.to_string());
                            }
                        }
                    }
                }
                let mut urls = vec![];
                for m in &all_mirrors {
                    let (scheme, rest) = url.split_once("://").unwrap_or(("", &url));
                    let (auth, path) = if scheme == "file" {
                        ("", rest.to_string())
                    } else {
                        match rest.split_once('/') {
                            Some((a, p)) => (a, format!("/{p}")),
                            None => (rest, String::new()),
                        }
                    };
                    let constructed = construct_url(m, &[auth, &path]);
                    urls.push(constructed);
                }
                urls.push(url.clone());
                if let Some(Json::Arr(mu)) = sj.get("mirror_urls") {
                    urls.extend(mu.iter().filter_map(|x| x.as_str().map(String::from)));
                }
                let mut overlay_urls = vec![];
                let mut overlay_integrity = vec![];
                if let Some(Json::Obj(ov)) = sj.get("overlay") {
                    for (name, integ) in ov {
                        let i = integ.as_str().unwrap_or("");
                        if i.trim().is_empty() {
                            return Err(format!(
                                "Missing integrity for overlay file {name} of module {key}"
                            ));
                        }
                        overlay_urls.push((
                            name.clone(),
                            AttrVal::List(vec![AttrVal::Str(join_url(
                                &self.url,
                                &[
                                    "modules",
                                    &key.name,
                                    &key.version.to_string(),
                                    "overlay",
                                    name,
                                ],
                            ))]),
                        ));
                        overlay_integrity.push((name.clone(), AttrVal::Str(i.to_string())));
                    }
                }
                let mut attrs = vec![
                    (
                        "urls".to_string(),
                        AttrVal::List(urls.into_iter().map(AttrVal::Str).collect()),
                    ),
                    ("integrity".into(), AttrVal::Str(integrity)),
                    (
                        "strip_prefix".into(),
                        AttrVal::Str(s("strip_prefix").unwrap_or_default()),
                    ),
                    (
                        "remote_patches".into(),
                        AttrVal::Dict(patches_of(&sj)?.into_iter().collect()),
                    ),
                    ("remote_file_urls".into(), AttrVal::Dict(overlay_urls)),
                    (
                        "remote_file_integrity".into(),
                        AttrVal::Dict(overlay_integrity),
                    ),
                    (
                        "remote_module_file_urls".into(),
                        AttrVal::List(vec![AttrVal::Str(module_file_url)]),
                    ),
                    (
                        "remote_module_file_integrity".into(),
                        AttrVal::Str(module_file_sri),
                    ),
                    (
                        "remote_patch_strip".into(),
                        AttrVal::Int(sj.get("patch_strip").and_then(|v| v.as_i64()).unwrap_or(0)),
                    ),
                ];
                if let Some(t) = s("archive_type").filter(|t| !t.is_empty()) {
                    attrs.push(("type".into(), AttrVal::Str(t)));
                }
                Ok(RepoSpec::new(HTTP_BZL, "http_archive", attrs))
            }
            "local_path" => {
                let is_abs = |s: &str| {
                    let b = s.as_bytes();
                    s.starts_with('/')
                        || s.starts_with('\\')
                        || (b.len() >= 3
                            && b[0].is_ascii_alphabetic()
                            && b[1] == b':'
                            && matches!(b[2], b'/' | b'\\'))
                };
                let normalize_slash_path = |raw: &str| -> String {
                    let unix = raw.replace('\\', "/");
                    let (prefix, rest) = if unix.len() >= 3
                        && unix.as_bytes()[0].is_ascii_alphabetic()
                        && unix.as_bytes()[1] == b':'
                        && unix.as_bytes()[2] == b'/'
                    {
                        (&unix[..3], &unix[3..])
                    } else if let Some(r) = unix.strip_prefix('/') {
                        ("/", r)
                    } else {
                        ("", unix.as_str())
                    };
                    let mut segs: Vec<&str> = Vec::new();
                    for s in rest.split('/') {
                        if s.is_empty() || s == "." {
                            continue;
                        } else if s == ".." {
                            if segs.last().is_some_and(|last| *last != "..") {
                                segs.pop();
                            } else if prefix.is_empty() {
                                segs.push("..");
                            }
                        } else {
                            segs.push(s);
                        }
                    }
                    if prefix.is_empty() && segs.is_empty() {
                        ".".to_string()
                    } else {
                        format!("{prefix}{}", segs.join("/"))
                    }
                };
                let path = s("path").unwrap_or_default();
                let mut p = path.clone();
                if !is_abs(&path) {
                    let reg_json = self.bazel_registry_json(hashes)?;
                    let base = reg_json
                        .as_ref()
                        .and_then(|j| j.get("module_base_path"))
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .ok_or_else(|| format!("Provided non local registry for module {key}"))?;
                    p = format!("{base}/{path}");
                    if !is_abs(&base) {
                        match &self.local_dir {
                            Some(d) => p = format!("{}/{p}", d.display()),
                            None => {
                                return Err(format!("Provided non local registry for module {key}"))
                            }
                        }
                    }
                }
                let p = normalize_slash_path(&p);
                Ok(RepoSpec::new(
                    LOCAL_BZL,
                    "local_repository",
                    vec![("path".into(), AttrVal::Str(p))],
                ))
            }
            "git_repository" => {
                let mut attrs: Vec<(String, AttrVal)> = Vec::new();
                for k in ["remote", "commit", "shallow_since", "tag", "strip_prefix"] {
                    if let Some(v) = s(k).filter(|v| !v.is_empty()) {
                        attrs.push((k.into(), AttrVal::Str(v)));
                    }
                }
                let init_submodules = sj
                    .get("init_submodules")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let verbose = sj.get("verbose").and_then(|v| v.as_bool()).unwrap_or(false);
                attrs.push(("init_submodules".into(), AttrVal::Bool(init_submodules)));
                attrs.push((
                    "recursive_init_submodules".into(),
                    AttrVal::Bool(init_submodules),
                ));
                attrs.push(("verbose".into(), AttrVal::Bool(verbose)));
                attrs.push((
                    "remote_module_file_urls".into(),
                    AttrVal::List(vec![AttrVal::Str(module_file_url)]),
                ));
                attrs.push((
                    "remote_module_file_integrity".into(),
                    AttrVal::Str(module_file_sri),
                ));
                attrs.push(("remote_patches".into(), AttrVal::Dict(patches_of(&sj)?)));
                attrs.push((
                    "remote_patch_strip".into(),
                    AttrVal::Int(sj.get("patch_strip").and_then(|v| v.as_i64()).unwrap_or(0)),
                ));
                Ok(RepoSpec::new(GIT_BZL, "git_repository", attrs))
            }
            other => Err(format!("Invalid source type \"{other}\" for module {key}")),
        }
    }

    /// `metadata.json` yanked versions (version -> reason). `None` if metadata is missing.
    pub fn yanked_versions(
        &self,
        module: &str,
        hashes: &mut FileHashes,
    ) -> Result<Option<BTreeMap<Version, String>>, String> {
        let url = join_url(&self.url, &["modules", module, "metadata.json"]);
        let txt = match self.grab_text(&url, false, hashes) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(None),
            Err(e) => {
                // `YankedVersionsFunction.compute`: transport and other I/O failures fail open with a warning.
                REGISTRY_WARNINGS.with(|w| {
                    w.borrow_mut().push(format!(
                        "WARNING: Could not read metadata file for module {module} from registry {}: {e}",
                        self.orig_url
                    ))
                });
                return Ok(None);
            }
        };
        if txt.trim().is_empty() {
            return Ok(None);
        }
        let j = match Json::parse(&txt) {
            Ok(j) => j,
            Err(e) => {
                // `IndexRegistry.getYankedVersions`: a malformed metadata file is a warning, the module is
                // treated as having no metadata. (The cause text is the JSON parser's, not Gson's.)
                let cause = match gson_lenient_error(&txt) {
                    Some(g) => format!("com.google.gson.stream.MalformedJsonException: {g}\nSee https://github.com/google/gson/blob/main/Troubleshooting.md#malformed-json"),
                    None => e.to_string(),
                };
                REGISTRY_WARNINGS.with(|w| {
                    w.borrow_mut().push(format!(
                        "WARNING: Could not read metadata file for module {module} from registry {}: Unable to parse json at url {url}: {cause}",
                        self.orig_url
                    ))
                });
                return Ok(None);
            }
        };
        let mut out = BTreeMap::new();
        if let Some(Json::Obj(y)) = j.get("yanked_versions") {
            for (k, v) in y {
                let ver = match Version::parse(k) {
                    Ok(v) => v,
                    Err(e) => {
                        REGISTRY_WARNINGS.with(|w| {
                            w.borrow_mut().push(format!(
                                "WARNING: Could not read metadata file for module {module} from registry {}: Could not parse module {module}'s metadata file: {e}",
                                self.orig_url
                            ))
                        });
                        return Ok(None);
                    }
                };
                let Some(reason) = v.as_str() else {
                    REGISTRY_WARNINGS.with(|w| {
                        w.borrow_mut().push(format!(
                            "WARNING: Could not read metadata file for module {module} from registry {}: Unable to parse json at url {url}: Expected a string yank reason for version {k}",
                            self.orig_url
                        ))
                    });
                    return Ok(None);
                };
                if out.insert(ver, reason.to_string()).is_some() {
                    REGISTRY_WARNINGS.with(|w| {
                        w.borrow_mut().push(format!(
                            "WARNING: Could not read metadata file for module {module} from registry {}: Unable to parse json at url {url}: duplicate key: {k}",
                            self.orig_url
                        ))
                    });
                    return Ok(None);
                }
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-bzlmod-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// Adds `modules/<name>/<version>/{MODULE.bazel,source.json}` (local_path source) to a registry.
    pub fn add_module(
        reg: &Path,
        name: &str,
        version: &str,
        module_bazel: &str,
        source_json: &str,
    ) {
        write(
            reg,
            &format!("modules/{name}/{version}/MODULE.bazel"),
            module_bazel,
        );
        write(
            reg,
            &format!("modules/{name}/{version}/source.json"),
            source_json,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    #[test]
    fn registry_tls_cache_is_scoped_to_resolution() {
        let outer = push_auth_context(Vec::new(), BTreeMap::new(), Default::default());
        let first = REGISTRY_AUTH.with(|ctx| ctx.borrow().tls_config.clone().unwrap());
        let same = REGISTRY_AUTH.with(|ctx| ctx.borrow().tls_config.clone().unwrap());
        assert!(std::sync::Arc::ptr_eq(&first, &same));
        {
            let _nested = push_auth_context(Vec::new(), BTreeMap::new(), Default::default());
            let nested = REGISTRY_AUTH.with(|ctx| ctx.borrow().tls_config.clone().unwrap());
            assert!(!std::sync::Arc::ptr_eq(&first, &nested));
        }
        let restored = REGISTRY_AUTH.with(|ctx| ctx.borrow().tls_config.clone().unwrap());
        assert!(std::sync::Arc::ptr_eq(&first, &restored));
        drop(outer);
        let next = push_auth_context(Vec::new(), BTreeMap::new(), Default::default());
        let fresh = REGISTRY_AUTH.with(|ctx| ctx.borrow().tls_config.clone().unwrap());
        assert!(!std::sync::Arc::ptr_eq(&first, &fresh));
        drop(next);
    }

    #[test]
    fn local_registry_module_and_source() {
        let d = tmpdir("reg1");
        add_module(
            &d,
            "foo",
            "1.0",
            "module(name='foo', version='1.0')",
            r#"{"type":"local_path","path":"/x/foo"}"#,
        );
        write(
            &d,
            "modules/foo/metadata.json",
            r#"{"yanked_versions":{"0.9":"bad"}}"#,
        );
        let r = Registry::new(&crate::file_url_for_path(&d)).unwrap();
        let mut hashes = FileHashes::new();
        let key = ModuleKey::new("foo", Version::parse("1.0").unwrap());
        assert!(r
            .get_module_file(&key, &mut hashes)
            .unwrap()
            .unwrap()
            .contains("foo"));
        let missing = ModuleKey::new("bar", Version::parse("1.0").unwrap());
        assert!(r.get_module_file(&missing, &mut hashes).unwrap().is_none());
        assert!(
            !hashes.is_empty(),
            "hashes must be recorded for file:// registries as in Bazel IndexRegistry.grabFile"
        );
        let spec = r.get_repo_spec(&key, &hashes.clone(), &mut hashes).unwrap();
        assert_eq!(spec.rule_name, "local_repository");
        let y = r.yanked_versions("foo", &mut hashes).unwrap().unwrap();
        assert_eq!(y.get(&Version::parse("0.9").unwrap()).unwrap(), "bad");
    }

    #[test]
    fn archive_source_with_mirrors_and_patches() {
        let d = tmpdir("reg2");
        add_module(
            &d,
            "foo",
            "1.0",
            "module(name='foo', version='1.0')",
            r#"{"url":"https://example.com/foo.tgz","integrity":"sha256-AAAA","strip_prefix":"foo-1.0","patches":{"p.patch":"sha256-BBBB"},"patch_strip":1}"#,
        );
        write(
            &d,
            "bazel_registry.json",
            r#"{"mirrors":["https://mirror.example/"]}"#,
        );
        let r = Registry::new(&crate::file_url_for_path(&d)).unwrap();
        let mut h = FileHashes::new();
        let key = ModuleKey::new("foo", Version::parse("1.0").unwrap());
        r.get_module_file(&key, &mut h).unwrap();
        let spec = r.get_repo_spec(&key, &h.clone(), &mut h).unwrap();
        assert_eq!(spec.rule_name, "http_archive");
        let urls = spec.attr("urls").unwrap().str_list();
        assert_eq!(urls[0], "https://mirror.example/example.com/foo.tgz");
        assert_eq!(urls[1], "https://example.com/foo.tgz");
        assert_eq!(spec.attr("remote_patch_strip"), Some(&AttrVal::Int(1)));
    }

    #[test]
    fn enforce_mode_requires_known_hash_on_remote_registry() {
        let r = Registry::new("https://example.com")
            .unwrap()
            .with_known_hashes(FileHashes::new(), KnownHashesMode::Enforce);
        let key = ModuleKey::new("foo", Version::parse("1.0").unwrap());
        let e = r.get_module_file(&key, &mut FileHashes::new()).unwrap_err();
        assert!(e.contains("Missing checksum for registry file"), "{e}");
    }

    #[test]
    fn lockfile_hashed_file_served_from_repo_cache_without_network() {
        let d = tmpdir("reg_lockfirst");
        let content = "module(name='foo', version='1.0')";
        let h = crate::hash::sha256_hex(content.as_bytes());
        let cache = crate::download::RepositoryCache::new(d.join("cache"));
        cache
            .put(
                &crate::hash::Checksum::sha256_hex(&h).unwrap(),
                content.as_bytes(),
                "",
            )
            .unwrap();
        let url = "http://127.0.0.1:9/reg";
        let key = ModuleKey::new("foo", Version::parse("1.0").unwrap());
        let mut known = FileHashes::new();
        known.insert(
            format!("{url}/modules/foo/1.0/MODULE.bazel"),
            Some(h.clone()),
        );
        let r = Registry::new(url)
            .unwrap()
            .with_known_hashes(known.clone(), KnownHashesMode::Enforce)
            .with_repo_cache(Some(d.join("cache")));
        let mut hashes = FileHashes::new();
        assert_eq!(
            r.get_module_file(&key, &mut hashes).unwrap().as_deref(),
            Some(content)
        );
        assert_eq!(hashes.values().next().unwrap().as_deref(), Some(h.as_str()));
        // Without the cache the (unreachable) registry is contacted and fails.
        let r2 = Registry::new(url)
            .unwrap()
            .with_known_hashes(known, KnownHashesMode::Enforce);
        assert!(r2.get_module_file(&key, &mut FileHashes::new()).is_err());
    }

    #[test]
    fn file_registry_ignores_hashes_and_permits_updates() {
        let d = tmpdir("reg_file_ignore");
        add_module(&d, "foo", "1.0", "module(name='foo', version='1.0')", "{}");
        let reg_url = crate::file_url_for_path(&d);
        let r = Registry::new(&reg_url)
            .unwrap()
            .with_known_hashes(FileHashes::new(), KnownHashesMode::Enforce);
        let key = ModuleKey::new("foo", Version::parse("1.0").unwrap());
        let mut hashes = FileHashes::new();
        // File registry must succeed even with Enforce mode because file:// ignores hashes
        let content = r.get_module_file(&key, &mut hashes).unwrap();
        assert!(content.is_some());
        // And hashes MUST be recorded for file:// registries per Bazel IndexRegistry.grabFile
        assert!(!hashes.is_empty());
        assert!(hashes
            .iter()
            .any(|(u, h)| u.starts_with("file://") && h.is_some()));
    }
}

/// Gson's (lenient) `JsonReader` message for a top-level object whose first member name is unquoted and is not
/// followed by a `:` (`{not json` -> `Expected ':' at line 1 column 7 path $.not`). Only this shape is modelled.
fn gson_lenient_error(txt: &str) -> Option<String> {
    let t = txt.trim_start();
    let lead = txt.len() - t.len();
    let rest = t.strip_prefix('{')?;
    let name_start = rest.len() - rest.trim_start().len();
    let r = &rest[name_start..];
    let name_len = r.find([
        ':', '=', ',', ';', '#', '[', ']', '{', '}', '\\', '/', ' ', '\n', '\r', '\t', '"', '\'',
    ])?;
    if name_len == 0 {
        return None;
    }
    let name = &r[..name_len];
    let after = &r[name_len..];
    let ws = after.len() - after.trim_start().len();
    let bad = after.trim_start().chars().next()?;
    if matches!(bad, ':' | '=') {
        return None;
    }
    // Position of the offending character (1-based line, column counted after consuming it).
    let consumed = &txt[..lead + 1 + name_start + name_len + ws];
    let line = consumed.matches('\n').count() + 1;
    let col = consumed
        .rsplit('\n')
        .next()
        .map(|l| l.chars().count())
        .unwrap_or(0)
        + 2;
    Some(format!(
        "Expected ':' at line {line} column {col} path $.{name}"
    ))
}

#[cfg(test)]
mod gson_tests {
    use super::gson_lenient_error;

    #[test]
    fn unquoted_name_without_colon_matches_gson() {
        assert_eq!(
            gson_lenient_error("{not json").as_deref(),
            Some("Expected ':' at line 1 column 7 path $.not")
        );
        assert_eq!(
            gson_lenient_error("{\n  abc 1}").as_deref(),
            Some("Expected ':' at line 2 column 8 path $.abc")
        );
        assert_eq!(gson_lenient_error("{a: 1}"), None);
        assert_eq!(gson_lenient_error("[1]"), None);
    }
}
