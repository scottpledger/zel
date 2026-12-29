//! `repository_ctx` / `module_ctx` / `path` implementations (host objects for Starlark).
//! Mirrors `StarlarkBaseExternalContext`, `StarlarkRepositoryContext`, `ModuleExtensionContext`
//! and `StarlarkPath`.

use crate::archive::{extract, ExtractOptions};
use crate::download::{DownloadRequest, Downloader, RepositoryCache};
use crate::model::AttrVal;
use crate::rt::*;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use zel_starlark::{EvalContext, StarlarkError, StructValue, Value};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CtxKind {
    Repository,
    Module,
}

#[derive(Clone)]
pub struct CtxData {
    pub kind: CtxKind,
    pub name: String,
    pub original_name: String,
    /// Canonical repo name this context runs for (the generated repo, or the extension's repo).
    pub canonical: String,
    /// Directory in which relative paths resolve and writes are allowed.
    pub dir: PathBuf,
    pub attr: Value,
    pub modules: Value,
    pub root_has_non_dev: bool,
    pub env_seen: Arc<Mutex<BTreeMap<String, Option<String>>>>,
    pub file_inputs: Arc<Mutex<BTreeMap<String, String>>>,
    /// Recorded inputs (`RepoRecordedInput` + value) in recording order: `("ENV:NAME", Some(value))`.
    #[allow(clippy::type_complexity)]
    pub rec: Arc<Mutex<Vec<(String, Option<String>)>>>,
    pub label_repo: String,
    pub label_pkg: String,
    pub reproducible: Arc<Mutex<bool>>,
    pub facts: Value,
    pub is_isolated: bool,
    pub extension_id: Option<String>,
    /// The repository rule is `remotable` (`repository_rule(remotable = True)`).
    pub remotable: bool,
    /// The `exec_properties` attribute of a remotable rule.
    pub exec_properties: BTreeMap<String, String>,
}

pub struct PendingDownload {
    pub owner: usize,
    #[allow(clippy::type_complexity)]
    pub receiver: Option<
        std::sync::mpsc::Receiver<(Result<crate::download::DownloadResult, String>, Vec<String>)>,
    >,
    /// Directory the archive is extracted into (`download_and_extract`) or the download target.
    pub output: PathBuf,
    pub target: PathBuf,
    pub allow_fail: bool,
    pub extract_after: bool,
    pub tmp_dir: Option<PathBuf>,
    pub extract_opts: Option<ExtractOptions>,
    pub deferred: Option<String>,
    pub canonical: String,
    pub urls: Vec<String>,
    pub report_cache_hit: bool,
}

fn register_pending_download(rt: &Arc<Rt>, pd: PendingDownload) -> usize {
    let mut st = rt.state.lock().unwrap();
    st.pending_downloads.push(Some(pd));
    st.pending_downloads.len() - 1
}

fn take_pending_download(rt: &Arc<Rt>, id_str: &str) -> Result<PendingDownload, StarlarkError> {
    let tok = id_str.split('|').next().unwrap_or(id_str);
    let idx: usize = tok
        .parse()
        .map_err(|_| StarlarkError("invalid pending_download id".into()))?;
    let mut st = rt.state.lock().unwrap();
    if idx >= st.pending_downloads.len() || st.pending_downloads[idx].is_none() {
        return Err(StarlarkError(
            "pending_download has already completed or is invalid".into(),
        ));
    }
    Ok(st.pending_downloads[idx].take().unwrap())
}

fn wait_pending_download(rt: &Arc<Rt>, id_str: &str) -> Result<Value, StarlarkError> {
    let mut pd = take_pending_download(rt, id_str)?;
    let Some(rx) = pd.receiver.take() else {
        return err("pending_download has no receiver");
    };
    let Ok((r, warnings)) = rx.recv() else {
        return err("Download thread terminated unexpectedly");
    };
    finish_download(rt, pd, r, warnings)
}

pub(crate) fn finish_pending_downloads(rt: &Arc<Rt>, owner: usize) -> Result<(), StarlarkError> {
    let ids: Vec<usize> = rt
        .state
        .lock()
        .unwrap()
        .pending_downloads
        .iter()
        .enumerate()
        .filter_map(|(id, download)| download.as_ref().filter(|d| d.owner == owner).map(|_| id))
        .collect();
    let mut first_error = None;
    for id in ids {
        if let Err(e) = wait_pending_download(rt, &id.to_string()) {
            if first_error.is_none() {
                first_error = Some(e);
            }
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Completes a download like `StarlarkBaseExternalContext.completeDownload` (plus extraction for
/// `download_and_extract`).
fn finish_download(
    rt: &Arc<Rt>,
    pd: PendingDownload,
    r: Result<crate::download::DownloadResult, String>,
    warnings: Vec<String>,
) -> Result<Value, StarlarkError> {
    for w in warnings {
        rt.info(w);
    }
    let cleanup = |tmp: &Option<PathBuf>| {
        if let Some(t) = tmp {
            let _ = std::fs::remove_dir_all(t);
        }
    };
    let res = match r {
        Ok(res) => res,
        Err(e) => {
            let e = if e.starts_with("java.io.") {
                e
            } else {
                format!("java.io.IOException: {e}")
            };
            if pd.allow_fail {
                if !pd.extract_after {
                    cleanup(&pd.tmp_dir);
                }
                return Ok(struct_value(vec![("success", Value::Bool(false))]));
            }
            return err(e);
        }
    };
    if res.from_cache && pd.report_cache_hit {
        let hit_url = if res.url.is_empty() {
            pd.urls.first().cloned().unwrap_or_default()
        } else {
            res.url.clone()
        };
        record_cache_hit(res.sha256.clone(), hit_url);
    }
    if let Some(m) = pd.deferred {
        return err(m);
    }
    let size = std::fs::metadata(&res.path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    if pd.extract_after {
        if let Some(opts) = &pd.extract_opts {
            let r = std::fs::create_dir_all(&pd.output)
                .map_err(|e| e.to_string())
                .and_then(|_| extract(&pd.target, &pd.output, opts));
            if let Err(e) = r {
                return err(java_extract_error(&pd.target, &pd.output, e));
            }
        }
        cleanup(&pd.tmp_dir);
    }
    Ok(struct_value(vec![
        ("success", Value::Bool(true)),
        ("sha256", str_value(res.sha256)),
        ("integrity", str_value(res.integrity)),
        ("size_bytes", int_value(size)),
    ]))
}

thread_local! {
    /// Indices (into `Rt::state.ctxs`) of the repository/module contexts this thread is running,
    /// outermost first.
    static THREAD_CTXS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The innermost live context registered on this thread, if any.
fn current_ctx_on_thread(ctxs: &[Option<CtxData>]) -> Option<CtxData> {
    THREAD_CTXS.with(|s| {
        s.borrow()
            .iter()
            .rev()
            .find_map(|i| ctxs.get(*i).and_then(std::clone::Clone::clone))
    })
}

thread_local! {
    /// Repository-cache hits of downloads done by repository rules of the repo currently being fetched
    /// (`CacheHitReportingModule`): `(hash, url)`.
    pub(crate) static CTX_CACHE_HITS: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn record_cache_hit(hash: String, url: String) {
    CTX_CACHE_HITS.with(|hits| {
        let mut hits = hits.borrow_mut();
        if !hits.iter().any(|hit| hit.0 == hash && hit.1 == url) {
            hits.push((hash, url));
        }
    });
}

/// Frames an archive extraction failure the way Bazel's `DecompressorValue` reports it.
fn java_extract_error(archive: &Path, dest: &Path, e: String) -> String {
    if e.starts_with("Expected a file with a")
        || e.starts_with("No decompressor found")
        || e.starts_with("java.io.")
    {
        e
    } else {
        // `DecompressorValue.decompress` reports the archive's parent directory, not the destination.
        let shown = archive.parent().unwrap_or(dest);
        let prefix = format!("{}: ", archive.display());
        let msg = e.strip_prefix(&prefix).unwrap_or(&e);
        format!(
            "java.io.IOException: Error extracting {} to {}: {}",
            archive.display(),
            shown.display(),
            crate::archive::java_message(msg)
        )
    }
}

fn int_arg(kw: &BTreeMap<String, Value>, name: &str) -> i64 {
    match kw.get(name) {
        Some(Value::Int(i)) => i.to_i64().unwrap_or(0),
        _ => 0,
    }
}

fn renamed_strip_prefix(
    method: &str,
    strip_prefix: &str,
    old: &str,
) -> Result<String, StarlarkError> {
    if old.is_empty() {
        return Ok(strip_prefix.to_string());
    }
    if strip_prefix.is_empty() {
        return Ok(old.to_string());
    }
    err(format!("{method}() got multiple values for parameter 'strip_prefix' (via compatibility alias 'stripPrefix')"))
}

fn validate_stripping(
    method: &str,
    strip_prefix: &str,
    strip_components: i64,
) -> Result<(), StarlarkError> {
    if strip_components < 0 {
        return err(format!("{method}() has an invalid argument for 'strip_components': {strip_components}. Must be non-negative."));
    }
    if !strip_prefix.is_empty() && strip_components > 0 {
        return err(format!("{method}() got multiple strip values. Only one of 'strip_prefix' or 'strip_components' can be set"));
    }
    Ok(())
}

/// `Dict.cast` failure text: `got dict<K, V> for 'what', want dict<string, W>`.
fn dict_cast_error(
    d: &[(Value, Value)],
    what: &str,
    want_val: &str,
    key_ok: impl Fn(&Value) -> bool,
    val_ok: impl Fn(&Value) -> bool,
) -> Option<StarlarkError> {
    let bad = d.iter().find(|(k, v)| !key_ok(k) || !val_ok(v))?;
    let kt = if key_ok(&bad.0) {
        "string"
    } else {
        bad.0.type_name()
    };
    let vt = if val_ok(&bad.1) {
        want_val
    } else {
        bad.1.type_name()
    };
    Some(StarlarkError(format!(
        "got dict<{kt}, {vt}> for '{what}', want dict<string, {want_val}>"
    )))
}

/// `getAuthHeaders(getAuthContents(auth))`: the validated `auth` dict as url -> entries.
fn parse_auth(
    v: Option<&Value>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, StarlarkError> {
    let mut out = BTreeMap::new();
    let Some(Value::Dict(d)) = v else {
        return Ok(out);
    };
    let entries: Vec<(Value, Value)> = d
        .lock()
        .unwrap()
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(e) = dict_cast_error(
        &entries,
        "auth",
        "dict",
        |k| matches!(k, Value::String(_)),
        |v| matches!(v, Value::Dict(_)),
    ) {
        return Err(e);
    }
    for (k, v) in entries {
        let (Value::String(url), Value::Dict(m)) = (k, v) else {
            continue;
        };
        let map: BTreeMap<String, Value> = m
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        let sget = |n: &str| map.get(n).map(std::string::ToString::to_string);
        match map
            .get("type")
            .map(std::string::ToString::to_string)
            .as_deref()
        {
            Some("basic") => {
                if !map.contains_key("login") || !map.contains_key("password") {
                    return err(format!("Found request to do basic auth for {url} without 'login' and 'password' being provided."));
                }
            }
            Some("pattern") => {
                let Some(pattern) = sget("pattern") else {
                    return err(format!("Found request to do pattern auth for {url} without a pattern being provided"));
                };
                for comp in ["password", "login"] {
                    if pattern.contains(&format!("<{comp}>")) && !map.contains_key(comp) {
                        return err(format!(
                            "Auth pattern contains <{comp}> but it was not provided in auth dict."
                        ));
                    }
                }
            }
            _ => {}
        }
        out.insert(
            url,
            map.iter()
                .map(|(k, v)| (k.clone(), v.to_string()))
                .collect(),
        );
    }
    Ok(out)
}

/// `getHeaderContents`: header name -> value(s) joined into one string.
fn parse_headers(v: Option<&Value>) -> Result<BTreeMap<String, String>, StarlarkError> {
    let mut out = BTreeMap::new();
    let Some(Value::Dict(d)) = v else {
        return Ok(out);
    };
    let entries: Vec<(Value, Value)> = d
        .lock()
        .unwrap()
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(bad) = entries.iter().find(|(k, _)| !matches!(k, Value::String(_))) {
        return err(format!(
            "got dict<{}, {}> for 'headers', want dict<string, unknown>",
            bad.0.type_name(),
            bad.1.type_name()
        ));
    }
    for (k, val) in entries {
        let value = match &val {
            Value::String(s) => s.clone(),
            Value::List(_) | Value::Tuple(_) => {
                let items = zel_starlark::eval::builtins::value_to_sequence(&val)?;
                let mut parts = vec![];
                for (i, it) in items.iter().enumerate() {
                    match it {
                        Value::String(s) => parts.push(s.clone()),
                        other => return err(format!("at index {i}, got {} for 'header values', want string", other.type_name())),
                    }
                }
                parts.join(",")
            }
            _ => return err("headers argument must be a dict whose keys are string and whose values are either string or sequence of string"),
        };
        out.insert(k.to_string(), value);
    }
    Ok(out)
}

#[allow(dead_code)]
fn is_localhost_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
}

/// `getUrls`: validates the `url` argument and drops plain-http URLs lacking a checksum.
fn get_urls(
    v: &Value,
    ensure_non_empty: bool,
    checksum_given: bool,
) -> Result<Vec<String>, StarlarkError> {
    let list: Vec<String> = match v {
        Value::String(s) => vec![s.clone()],
        other => {
            let mut out = vec![];
            for it in zel_starlark::eval::builtins::value_to_sequence(other)? {
                match it {
                    Value::String(s) => out.push(s),
                    o => return err(format!("Expected a string or sequence of strings for 'url' argument, but got '{}' item in the sequence", o.type_name())),
                }
            }
            out
        }
    };
    if ensure_non_empty && list.is_empty() {
        return err("java.io.IOException: urls not set");
    }
    let mut out = vec![];
    for u in list {
        let parsed = str::parse::<crate::download::Url>(&u)
            .map_err(|_| StarlarkError(format!("java.io.IOException: Bad URL: {u}")))?;
        if !matches!(
            parsed.scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "file"
        ) {
            return err(format!(
                "java.io.IOException: Unsupported protocol: {}",
                parsed.scheme
            ));
        }
        if !checksum_given {
            if !parsed.scheme.eq_ignore_ascii_case("http") {
                out.push(u);
            }
        } else {
            out.push(u);
        }
    }
    if ensure_non_empty && out.is_empty() {
        return err("java.io.IOException: No URLs left after removing plain http URLs due to missing checksum. Please provide either a checksum or an https download location.");
    }
    Ok(out)
}

/// `Path.createTempDirectory("temp")`: a fresh `temp<digits>` directory under `parent`.
fn make_temp_dir(parent: &Path) -> Result<PathBuf, StarlarkError> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        ^ ((std::process::id() as u64) << 32);
    loop {
        let p = parent.join(format!("temp{n}"));
        match std::fs::create_dir(&p) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).map_err(
                        |e| {
                            StarlarkError(format!(
                                "java.io.IOException: {} ({})",
                                p.display(),
                                errno_text(&e)
                            ))
                        },
                    )?;
                }
                return Ok(p);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n = n.wrapping_add(7919),
            Err(e) => {
                return err(format!(
                    "java.io.IOException: {} ({})",
                    p.display(),
                    errno_text(&e)
                ))
            }
        }
    }
}

fn err<T>(m: impl Into<String>) -> Result<T, StarlarkError> {
    Err(StarlarkError(m.into()))
}

fn s_err<T>(r: Result<T, String>) -> Result<T, StarlarkError> {
    r.map_err(StarlarkError)
}

/// Coerces and validates `kw` against attribute definitions, returning typed values.
pub fn validate_attrs(
    rule: &str,
    defs: &[(String, crate::rt::AttrDef)],
    kw: &BTreeMap<String, Value>,
) -> Result<(), StarlarkError> {
    for k in kw.keys() {
        if k != "name" && !defs.iter().any(|(n, _)| n == k) {
            let rname = kw
                .get("name")
                .and_then(|v| match v {
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let mut names: Vec<&str> = defs.iter().map(|(n, _)| n.as_str()).collect();
            names.push("name");
            let hint = crate::ctxargs::did_you_mean(k, &names);
            return err(format!("in call to '{rule}' repo rule with name '{rname}', unknown attribute '{k}' provided{hint}"));
        }
    }
    for (n, d) in defs {
        match kw.get(n) {
            None | Some(Value::None) => {
                if d.mandatory {
                    let rname = kw
                        .get("name")
                        .and_then(|v| v.as_str().map(String::from))
                        .unwrap_or_default();
                    return err(format!("in call to '{rule}' repo rule with name '{rname}', mandatory attribute '{n}' isn't being specified"));
                }
            }
            Some(v) => check_type(rule, n, d, v)?,
        }
    }
    Ok(())
}

/// Argument validation for a repository rule call (`RepositoryRuleFunction` / attribute coercion): unknown attribute,
/// type mismatch with Bazel's wording, then the remaining checks (mandatory, allowed values).
pub fn validate_repo_rule_call(
    rule: &str,
    defs: &[(String, crate::rt::AttrDef)],
    kw: &BTreeMap<String, Value>,
    order: &[String],
) -> Result<(), StarlarkError> {
    let rname = kw
        .get("name")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    // Implicit attributes of every rule class; `repo_mapping` is not available to bzlmod repo rule calls.
    let implicit = ["tags", "visibility", "deprecation"];
    let mut kw2 = kw.clone();
    for i in implicit {
        kw2.remove(i);
    }
    let defs2: Vec<(String, crate::rt::AttrDef)> = defs
        .iter()
        .filter(|(n, _)| n != "repo_mapping")
        .cloned()
        .collect();
    // unknown attributes first (via the generic check), then types
    let keys: Vec<&String> = if !order.is_empty()
        && order
            .iter()
            .all(|k| kw2.contains_key(k) || !kw.contains_key(k))
    {
        let mut v: Vec<&String> = order.iter().filter(|k| kw2.contains_key(*k)).collect();
        for k in kw2.keys() {
            if !v.contains(&k) {
                v.push(k);
            }
        }
        v
    } else {
        kw2.keys().collect()
    };
    for k in keys {
        if k != "name" && !defs2.iter().any(|(n, _)| n == k) {
            // report the first unknown attribute in call order
            let mut only = BTreeMap::new();
            only.insert(
                "name".to_string(),
                kw2.get("name").cloned().unwrap_or(Value::None),
            );
            only.insert(k.clone(), kw2[k].clone());
            return validate_attrs(rule, &defs2, &only);
        }
    }
    for (k, v) in &kw2 {
        if matches!(v, Value::None) || k == "name" {
            continue;
        }
        let Some((_, d)) = defs2.iter().find(|(n, _)| n == k) else {
            continue;
        };
        if let Some(msg) = repo_attr_coercion_error(k, d.kind.as_str(), v) {
            return err(format!(
                "in call to '{rule}' repo rule with name '{rname}', {msg}"
            ));
        }
    }
    validate_attrs(rule, &defs2, &kw2)
}

/// Argument validation for a module extension tag call (`TypeCheckedTag.create`):
/// unlike `repository_rule` calls, tags have NO implicit `name`, `tags`, `visibility`,
/// `deprecation`, or `repo_mapping` attributes unless explicitly declared in `tag_class(attrs = ...)`.
pub fn validate_tag_call(
    tag_name: &str,
    defs: &[(String, crate::rt::AttrDef)],
    kw: &BTreeMap<String, Value>,
    order: &[String],
) -> Result<(), StarlarkError> {
    let keys: Vec<&String> = if !order.is_empty() {
        let mut v: Vec<&String> = order.iter().filter(|k| kw.contains_key(*k)).collect();
        for k in kw.keys() {
            if !v.contains(&k) {
                v.push(k);
            }
        }
        v
    } else {
        kw.keys().collect()
    };
    for k in keys {
        if !defs.iter().any(|(n, _)| n == k) {
            let names: Vec<&str> = defs.iter().map(|(n, _)| n.as_str()).collect();
            let hint = crate::ctxargs::did_you_mean(k, &names);
            return err(format!(
                "in '{tag_name}' tag, unknown attribute '{k}' provided{hint}"
            ));
        }
    }
    for (k, v) in kw {
        if matches!(v, Value::None) {
            continue;
        }
        let Some((_, d)) = defs.iter().find(|(n, _)| n == k) else {
            continue;
        };
        if let Some(msg) = repo_attr_coercion_error(k, d.kind.as_str(), v) {
            return err(format!("in '{tag_name}' tag, {msg}"));
        }
    }
    for (n, d) in defs {
        match kw.get(n) {
            None | Some(Value::None) => {
                if d.mandatory {
                    return err(format!(
                        "in '{tag_name}' tag, mandatory attribute '{n}' isn't being specified"
                    ));
                }
            }
            Some(v) => check_type(tag_name, n, d, v)?,
        }
    }
    Ok(())
}

/// Validates label syntax and repo visibility on a tag call (`TypeCheckedTag.create`).
pub fn check_tag_labels(
    rt: &Arc<Rt>,
    tag_name: &str,
    defs: &[(String, crate::rt::AttrDef)],
    kw: &BTreeMap<String, Value>,
    owner: &str,
) -> Result<(), StarlarkError> {
    for (k, v) in kw {
        let Some((_, d)) = defs.iter().find(|(n, _)| n == k) else {
            continue;
        };
        let a = AttrVal::from_value(v);
        let mut raws: Vec<String> = vec![];
        match (d.kind.as_str(), &a) {
            ("label", AttrVal::Str(s) | AttrVal::Label(s)) => raws.push(s.clone()),
            ("label_list", AttrVal::List(l)) => {
                raws.extend(l.iter().filter_map(|e| e.as_str().map(String::from)))
            }
            ("label_keyed_string_dict", AttrVal::Dict(m) | AttrVal::LabelDict(m)) => {
                raws.extend(m.iter().map(|(k, _)| k.clone()))
            }
            ("string_keyed_label_dict", AttrVal::Dict(m)) => {
                raws.extend(m.iter().filter_map(|(_, e)| e.as_str().map(String::from)))
            }
            ("label_list_dict", AttrVal::Dict(m)) => {
                for (_, e) in m {
                    if let AttrVal::List(l) = e {
                        raws.extend(l.iter().filter_map(|e| e.as_str().map(String::from)));
                    }
                }
            }
            _ => {}
        }
        for raw in raws {
            if !raw.starts_with('@')
                && !raw.starts_with("//")
                && !raw.starts_with(':')
                && raw.contains(':')
            {
                return err(format!(
                    "in '{tag_name}' tag, invalid label '{raw}' in attribute '{k}': invalid target name '{raw}': target names may not contain ':'"
                ));
            }
            let after_repo = match raw.find("//") {
                Some(i) if raw.starts_with('@') || raw.starts_with("//") => &raw[i + 2..],
                _ => raw.as_str(),
            };
            if let Some((_, name)) = after_repo.split_once(':') {
                if name.contains(':') {
                    return err(format!(
                        "in '{tag_name}' tag, invalid label '{raw}' in attribute '{k}': invalid target name '{name}': target names may not contain ':'"
                    ));
                }
            }
            if raw.starts_with('@') && !raw.starts_with("@@") {
                if let Ok((repo, _, _)) = rt.resolve_label(&raw, owner, "") {
                    if repo.starts_with("[unknown repo") {
                        let apparent = raw[1..].split("//").next().unwrap_or("");
                        let who = if owner.is_empty() {
                            "the root module".to_string()
                        } else {
                            format!("module '{owner}'")
                        };
                        return err(format!(
                            "in '{tag_name}' tag, no repository visible as '@{apparent}' to {who}, but referenced by label '{raw}' in attribute '{k}'"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Label-typed attributes of a repo rule call: target-name syntax and (for calls made from a `MODULE.bazel` file of
/// `owner`) visibility of the repo a label refers to.
pub fn check_repo_rule_labels(
    rt: &Arc<Rt>,
    rule: &str,
    defs: &[(String, crate::rt::AttrDef)],
    kw: &BTreeMap<String, Value>,
    owner: Option<&str>,
) -> Result<(), StarlarkError> {
    let rname = kw
        .get("name")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    for (k, v) in kw {
        let Some((_, d)) = defs.iter().find(|(n, _)| n == k) else {
            continue;
        };
        let a = AttrVal::from_value(v);
        let mut raws: Vec<String> = vec![];
        match (d.kind.as_str(), &a) {
            ("label", AttrVal::Str(s) | AttrVal::Label(s)) => raws.push(s.clone()),
            ("label_list", AttrVal::List(l)) => {
                raws.extend(l.iter().filter_map(|e| e.as_str().map(String::from)))
            }
            ("label_keyed_string_dict", AttrVal::Dict(m) | AttrVal::LabelDict(m)) => {
                raws.extend(m.iter().map(|(k, _)| k.clone()))
            }
            ("string_keyed_label_dict", AttrVal::Dict(m)) => {
                raws.extend(m.iter().filter_map(|(_, e)| e.as_str().map(String::from)))
            }
            ("label_list_dict", AttrVal::Dict(m)) => {
                for (_, e) in m {
                    if let AttrVal::List(l) = e {
                        raws.extend(l.iter().filter_map(|e| e.as_str().map(String::from)));
                    }
                }
            }
            _ => {}
        }
        for raw in raws {
            if !raw.starts_with('@')
                && !raw.starts_with("//")
                && !raw.starts_with(':')
                && raw.contains(':')
            {
                return err(format!(
                    "in call to '{rule}' repo rule with name '{rname}', invalid label '{raw}' in attribute '{k}': invalid target name '{raw}': target names may not contain ':'"
                ));
            }
            let after_repo = match raw.find("//") {
                Some(i) if raw.starts_with('@') || raw.starts_with("//") => &raw[i + 2..],
                _ => raw.as_str(),
            };
            if let Some((_, name)) = after_repo.split_once(':') {
                if name.contains(':') {
                    return err(format!(
                        "in call to '{rule}' repo rule with name '{rname}', invalid label '{raw}' in attribute '{k}': invalid target name '{name}': target names may not contain ':'"
                    ));
                }
            }
            if let (Some(o), true) = (owner, raw.starts_with('@') && !raw.starts_with("@@")) {
                if let Ok((repo, _, _)) = rt.resolve_label(&raw, o, "") {
                    if repo.starts_with("[unknown repo") {
                        let apparent = raw[1..].split("//").next().unwrap_or("");
                        let who = if o.is_empty() {
                            "the root module".to_string()
                        } else {
                            format!("module '{o}'")
                        };
                        return err(format!(
                            "in call to '{rule}' repo rule with name '{rname}', no repository visible as '@{apparent}' to {who}, but referenced by label '{raw}' in attribute '{k}'"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn attr_val_is_i32(a: &AttrVal) -> bool {
    matches!(a, AttrVal::Int(i) if i32::try_from(*i).is_ok())
}

/// Returns Bazel's `Type.convert` error suffix when `v` cannot be coerced to `kind` (`Type.java`).
fn repo_attr_coercion_error(attr_name: &str, kind: &str, v: &Value) -> Option<String> {
    let a = AttrVal::from_value(v);
    let (ty, elem): (&str, Option<&str>) = match kind {
        "string" | "label" | "output" => ("string", None),
        "int" => ("int", None),
        "bool" => ("boolean", None),
        "string_list" | "output_list" => ("list(string)", Some("string")),
        "label_list" => ("list(label)", Some("string")),
        "int_list" => ("list(int)", Some("int")),
        "string_dict" => ("dict(string, string)", Some("dict")),
        "string_list_dict" => ("dict(string, list(string))", Some("dict")),
        "label_keyed_string_dict" => ("dict(label, string)", Some("dict")),
        "string_keyed_label_dict" => ("dict(string, label)", Some("dict")),
        "label_list_dict" => ("dict(string, list(label))", Some("dict")),
        _ => return None,
    };
    let type_mismatch = |want_ty: &str, what: &str, repr_val: String, got_ty: &str| {
        format!("expected value of type '{want_ty}' for {what}, but got {repr_val} ({got_ty})")
    };
    match elem {
        None => match kind {
            "int" => {
                if !matches!(a, AttrVal::Int(_) | AttrVal::BigInt(_)) {
                    Some(type_mismatch(
                        ty,
                        &format!("attribute '{attr_name}'"),
                        v.repr(),
                        v.type_name(),
                    ))
                } else if !attr_val_is_i32(&a) {
                    Some(format!(
                        "for attribute '{attr_name}', got {}, want value in signed 32-bit range",
                        a.repr()
                    ))
                } else {
                    None
                }
            }
            "bool" => {
                if matches!(a, AttrVal::Bool(_) | AttrVal::Int(0) | AttrVal::Int(1)) {
                    None
                } else {
                    Some(type_mismatch(
                        ty,
                        &format!("attribute '{attr_name}'"),
                        v.repr(),
                        v.type_name(),
                    ))
                }
            }
            "string" => {
                if matches!(a, AttrVal::Str(_)) {
                    None
                } else {
                    Some(type_mismatch(
                        ty,
                        &format!("attribute '{attr_name}'"),
                        v.repr(),
                        v.type_name(),
                    ))
                }
            }
            _ => {
                if matches!(a, AttrVal::Str(_) | AttrVal::Label(_)) {
                    None
                } else {
                    Some(type_mismatch(
                        ty,
                        &format!("attribute '{attr_name}'"),
                        v.repr(),
                        v.type_name(),
                    ))
                }
            }
        },
        Some("dict") => match &a {
            AttrVal::Dict(entries) | AttrVal::LabelDict(entries) => {
                for (_, val) in entries {
                    let vok = match kind {
                        "string_list_dict" => {
                            matches!(val, AttrVal::List(l) if l.iter().all(|e| matches!(e, AttrVal::Str(_))))
                        }
                        "label_list_dict" => {
                            matches!(val, AttrVal::List(l) if l.iter().all(|e| matches!(e, AttrVal::Str(_) | AttrVal::Label(_))))
                        }
                        "string_keyed_label_dict" => {
                            matches!(val, AttrVal::Str(_) | AttrVal::Label(_))
                        }
                        _ => matches!(val, AttrVal::Str(_)),
                    };
                    if !vok {
                        return Some(type_mismatch(
                            "string",
                            "dict value element",
                            val.repr(),
                            val.type_name(),
                        ));
                    }
                }
                None
            }
            _ => Some(type_mismatch(
                ty,
                &format!("attribute '{attr_name}'"),
                v.repr(),
                v.type_name(),
            )),
        },
        Some(el) => match &a {
            AttrVal::List(l) => {
                for (idx, e) in l.iter().enumerate() {
                    if kind == "int_list" {
                        if !matches!(e, AttrVal::Int(_) | AttrVal::BigInt(_)) {
                            return Some(type_mismatch(
                                el,
                                "list element",
                                e.repr(),
                                e.type_name(),
                            ));
                        }
                        if !attr_val_is_i32(e) {
                            return Some(format!(
                                "for element {idx} of attribute '{attr_name}', got {}, want value in signed 32-bit range",
                                e.repr()
                            ));
                        }
                        continue;
                    }
                    let scalar_ok = if kind == "string_list" {
                        matches!(e, AttrVal::Str(_))
                    } else if el == "string" {
                        matches!(e, AttrVal::Str(_) | AttrVal::Label(_))
                    } else {
                        true
                    };
                    if !scalar_ok {
                        return Some(type_mismatch(el, "list element", e.repr(), e.type_name()));
                    }
                }
                None
            }
            _ => Some(type_mismatch(
                ty,
                &format!("attribute '{attr_name}'"),
                v.repr(),
                v.type_name(),
            )),
        },
    }
}

fn check_type(rule: &str, n: &str, d: &AttrDef, v: &Value) -> Result<(), StarlarkError> {
    let a = AttrVal::from_value(v);
    let bad = |want: &str| {
        err(format!(
            "in attribute '{n}' of '{rule}' rule: got value of type '{}', want '{want}'",
            v.type_name()
        ))
    };
    match d.kind.as_str() {
        "string" => {
            if !matches!(a, AttrVal::Str(_)) {
                return bad("string");
            }
            if !d.values.is_empty() && !d.values.contains(&a) {
                return err(format!(
                    "{rule}: expected value of type '{}' for attribute '{n}' to be one of [{}], but got {}",
                    "string",
                    d.values.iter().map(super::model::AttrVal::repr).collect::<Vec<_>>().join(", "),
                    a.repr()
                ));
            }
        }
        "int" => {
            if !matches!(a, AttrVal::Int(_) | AttrVal::BigInt(_)) {
                return bad("int");
            }
            if !attr_val_is_i32(&a) {
                return err(format!(
                    "for attribute '{n}', got {}, want value in signed 32-bit range",
                    a.repr()
                ));
            }
            if !d.values.is_empty() && !d.values.contains(&a) {
                return err(format!(
                    "{rule}: expected value of type '{}' for attribute '{n}' to be one of [{}], but got {}",
                    "int",
                    d.values.iter().map(super::model::AttrVal::repr).collect::<Vec<_>>().join(", "),
                    a.repr()
                ));
            }
        }
        "bool" => {
            if !matches!(a, AttrVal::Bool(_) | AttrVal::Int(0) | AttrVal::Int(1)) {
                return bad("bool");
            }
        }
        "string_list" | "label_list" | "int_list" | "output_list" => match &a {
            AttrVal::List(l) => {
                if !d.allow_empty && l.is_empty() {
                    return err(format!("attribute '{n}' in '{rule}' rule may not be empty"));
                }
                for (idx, e) in l.iter().enumerate() {
                    if d.kind == crate::model::AttrKind::IntList {
                        if !matches!(e, AttrVal::Int(_) | AttrVal::BigInt(_)) {
                            return bad(d.kind.as_str());
                        }
                        if !attr_val_is_i32(e) {
                            return err(format!(
                                "for element {idx} of attribute '{n}', got {}, want value in signed 32-bit range",
                                e.repr()
                            ));
                        }
                        continue;
                    }
                    let ok = if d.kind == crate::model::AttrKind::StringList {
                        matches!(e, AttrVal::Str(_))
                    } else {
                        matches!(e, AttrVal::Str(_) | AttrVal::Label(_))
                    };
                    if !ok {
                        return bad(d.kind.as_str());
                    }
                }
            }
            _ => return bad(d.kind.as_str()),
        },
        "string_dict"
        | "string_list_dict"
        | "label_keyed_string_dict"
        | "string_keyed_label_dict"
        | "label_list_dict" => {
            if !matches!(a, AttrVal::Dict(_) | AttrVal::LabelDict(_)) {
                return bad(d.kind.as_str());
            }
        }
        "label" | "output" if !matches!(a, AttrVal::Str(_) | AttrVal::Label(_)) => {
            return bad("string");
        }
        _ => {}
    }
    Ok(())
}

/// Builds the `attr` struct (typed values, defaults applied, label attrs resolved).
pub fn build_attr_struct(
    rt: &Arc<Rt>,
    defs: &[(String, AttrDef)],
    given: &[(String, AttrVal)],
    label_repo: &str,
    label_pkg: &str,
    // Repository and package of the `.bzl` that defines the rule / tag class: label-typed
    // *defaults* are relative to it, given values to the user's.
    def_ctx: (&str, &str),
) -> Result<Value, String> {
    let mut out: Vec<(String, Value)> = vec![];
    let get = |n: &str| given.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    let mut seen: Vec<&str> = vec![];
    let conv = |kind: &str, v: &AttrVal, is_default: bool| -> Result<Value, String> {
        let (cr, cp) = if is_default {
            def_ctx
        } else {
            (label_repo, label_pkg)
        };
        let lbl = |s: &str| -> Result<Value, String> {
            // Label attributes accept labels relative to the package (`foo.bzl` is `:foo.bzl`).
            let rel;
            let s = if !s.starts_with('@') && !s.starts_with('/') && !s.starts_with(':') {
                rel = format!(":{s}");
                rel.as_str()
            } else {
                s
            };
            let (r, p, n) = rt.resolve_label(s, cr, cp)?;
            if !is_default {
                if let Some(rest) = s.strip_prefix('@').filter(|r| !r.starts_with('@')) {
                    let apparent = rest
                        .split_once("//")
                        .map(|x| x.0)
                        .unwrap_or(rest)
                        .to_string();
                    crate::rt::RECORD_TAG_MAPPINGS.with(|g| {
                        if let Some(v) = g.borrow_mut().as_mut() {
                            let e = (cr.to_string(), apparent, r.clone());
                            if !v.contains(&e) {
                                v.push(e);
                            }
                        }
                    });
                }
            }
            Ok(rt.label_value(&r, &p, &n))
        };
        Ok(match (kind, v) {
            ("label", AttrVal::Str(s) | AttrVal::Label(s)) => lbl(s)?,
            ("label_list", AttrVal::List(l)) => list_value(
                l.iter()
                    .map(|x| lbl(x.as_str().unwrap_or("")))
                    .collect::<Result<_, _>>()?,
            ),
            ("string_keyed_label_dict", AttrVal::Dict(d)) => {
                let mut items = vec![];
                for (k, val) in d {
                    items.push((str_value(k), lbl(val.as_str().unwrap_or(""))?));
                }
                dict_value(items)
            }
            ("label_keyed_string_dict", AttrVal::Dict(d) | AttrVal::LabelDict(d)) => {
                let mut items = vec![];
                for (k, val) in d {
                    items.push((lbl(k)?, val.to_value()));
                }
                dict_value(items)
            }
            ("label_list_dict", AttrVal::Dict(d)) => {
                let mut items = vec![];
                for (k, val) in d {
                    let list = match val {
                        AttrVal::List(l) => list_value(
                            l.iter()
                                .map(|x| lbl(x.as_str().unwrap_or("")))
                                .collect::<Result<_, _>>()?,
                        ),
                        other => other.to_value(),
                    };
                    items.push((str_value(k), list));
                }
                dict_value(items)
            }
            ("bool", AttrVal::Int(i)) => Value::Bool(*i != 0),
            _ => v.to_value(),
        })
    };
    for (n, d) in defs {
        seen.push(n);
        let v = match get(n) {
            Some(AttrVal::None) | None => match &d.default {
                Some(def) => conv(d.kind.as_str(), def, true)?,
                None => match d.kind.as_str() {
                    "string" => str_value(""),
                    "int" => int_value(0),
                    "bool" => Value::Bool(false),
                    "string_list" | "label_list" | "int_list" | "output_list" => list_value(vec![]),
                    "string_dict"
                    | "string_list_dict"
                    | "label_keyed_string_dict"
                    | "string_keyed_label_dict"
                    | "label_list_dict" => dict_value(vec![]),
                    _ => Value::None,
                },
            },
            Some(v) => conv(d.kind.as_str(), &v, false)?,
        };
        out.push((n.clone(), v));
    }
    let m: BTreeMap<String, Value> = out.into_iter().collect();
    let value = Value::Struct(Arc::new(zel_starlark::StructValue::new_attr(m)));
    value.freeze();
    Ok(value)
}

pub fn host_os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac os x"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

pub fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_os = "macos") {
        "x86_64"
    } else {
        "amd64"
    }
}

fn os_value(rt: &Rt) -> Value {
    let mut fields = BTreeMap::new();
    fields.insert("name".to_string(), str_value(host_os_name()));
    fields.insert("arch".to_string(), str_value(host_arch()));
    fields.insert(
        "environ".to_string(),
        dict_value(
            rt.client_env()
                .iter()
                .map(|(k, v)| (str_value(k), str_value(v)))
                .collect(),
        ),
    );
    // `StarlarkOS` has no `repr`: Bazel prints it as an opaque object (never the environment).
    Value::Struct(Arc::new(StructValue::new_opaque(
        fields,
        "com.google.devtools.build.lib.bazel.repository.starlark.StarlarkOS",
    )))
}

pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                // Only a normal component can be cancelled; a leading `..` on a relative path is
                // kept, and `..` at a root stays at the root (`StarlarkPath`/`PathFragment`).
                match out.components().next_back() {
                    Some(Component::Normal(_)) => {
                        out.pop();
                    }
                    Some(Component::RootDir | Component::Prefix(_)) => {}
                    _ => out.push(".."),
                }
            }
            Component::CurDir => {}
            o => out.push(o.as_os_str()),
        }
    }
    out
}

impl CtxData {
    fn resolve(&self, rt: &Arc<Rt>, v: &Value) -> Result<PathBuf, StarlarkError> {
        match v {
            Value::String(s) => {
                if let Some(rest) = s.strip_prefix("@@[unknown repo '") {
                    let apparent = rest.split('\'').next().unwrap_or("");
                    let (repo_part, tail) = s
                        .strip_prefix("@@")
                        .unwrap()
                        .split_once("//")
                        .unwrap_or((&s[2..], ""));
                    let not_vis = zel_cmdline::RepositoryName::parse_unknown_repo_marker(repo_part)
                        .and_then(|r| r.not_visible_error_message())
                        .unwrap_or_else(|| {
                            let from = repo_part
                                .rsplit("requested from ")
                                .next()
                                .unwrap_or("@@]")
                                .trim_end_matches(']');
                            let origin = if from == "@@" {
                                "main repository".to_string()
                            } else {
                                format!("repository '{from}'")
                            };
                            format!("No repository visible as '@{apparent}' from {origin}")
                        });
                    return err(format!(
                        "Unable to load package for @@{repo_part}//{tail}: The repository '@@{repo_part}' could not be resolved: {not_vis}"
                    ));
                }
                let p = Path::new(s);
                Ok(normalize(&if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    self.dir.join(p)
                }))
            }
            Value::Host(k, id) if k == "path" => Ok(PathBuf::from(id)),
            Value::Label(l) => {
                if !l.repository().is_visible() {
                    let repo_disp = l.repository().canonical_form();
                    let not_vis = l
                        .repository()
                        .not_visible_error_message()
                        .unwrap_or_default();
                    let pkg = l.package_name();
                    return err(format!(
                        "Unable to load package for {repo_disp}//{pkg}:{}: The repository '{repo_disp}' could not be resolved: {not_vis}",
                        l.name()
                    ));
                }
                let repo = l.repository().name().to_string();
                let dir = match rt.fetch_repo_detailed(&repo) {
                    Ok(dir) => dir,
                    Err(crate::fetch::FetchRepoError::ModuleExtension(e)) => {
                        crate::fetch::record_nested_extension_error(&e);
                        return Err(StarlarkError(e));
                    }
                    Err(e) => return Err(StarlarkError(e.into_message())),
                };
                let pkg = l.package_name();
                let base = if pkg.is_empty() { dir } else { dir.join(pkg) };
                let resolved = base.join(l.name());
                let watch_mode = if rt.opts.incompatible_no_implicit_watch_label {
                    "no"
                } else {
                    "auto"
                };
                maybe_watch(rt, self, &resolved, watch_mode)?;
                Ok(resolved)
            }
            other => err(format!(
                "path() got argument of type '{}', want 'string', 'Label' or 'path'",
                other.type_name()
            )),
        }
    }

    fn check_writable(&self, p: &Path) -> Result<(), StarlarkError> {
        if normalize(p).starts_with(&self.dir) {
            Ok(())
        } else {
            err(format!(
                "Cannot write outside of the repository directory for path {}",
                p.display()
            ))
        }
    }
}

fn arg<'a>(
    pos: &'a [Value],
    kw: &'a BTreeMap<String, Value>,
    i: usize,
    name: &str,
) -> Option<&'a Value> {
    pos.get(i)
        .or_else(|| kw.get(name))
        .filter(|v| !matches!(v, Value::None))
}

fn str_arg(
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    i: usize,
    name: &str,
    default: &str,
) -> Result<String, StarlarkError> {
    match arg(pos, kw, i, name) {
        None => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(o) => err(format!(
            "for parameter '{name}', got {}, want 'string'",
            o.type_name()
        )),
    }
}

fn bool_arg(
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    i: usize,
    name: &str,
    default: bool,
) -> bool {
    arg(pos, kw, i, name)
        .map(zel_starlark::Value::is_truthy)
        .unwrap_or(default)
}

#[allow(dead_code)]
fn str_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    if let Some(Value::Dict(d)) = v {
        for (k, v) in &d.lock().unwrap().entries {
            m.insert(k.to_string(), v.to_string());
        }
    }
    m
}

#[allow(dead_code)]
fn url_list(v: Option<&Value>) -> Result<Vec<String>, StarlarkError> {
    match v {
        Some(Value::String(s)) => {
            if s.is_empty() {
                err("urls not set")
            } else {
                Ok(vec![s.clone()])
            }
        }
        Some(Value::List(_)) | Some(Value::Tuple(_)) => {
            let l = v.unwrap().to_string_list();
            if l.is_empty() {
                err("urls not set")
            } else {
                Ok(l)
            }
        }
        _ => err("urls not set"),
    }
}

fn check_ctx_kwargs(
    fname: &str,
    kw: &BTreeMap<String, Value>,
    allowed: &[&str],
) -> Result<(), StarlarkError> {
    for k in kw.keys() {
        if !allowed.contains(&k.as_str()) {
            if fname == "template" && k == "watch" {
                return err(
                    "template() got unexpected keyword argument 'watch' (did you mean 'path'?)"
                        .to_string(),
                );
            }
            return err(format!("{fname}() got unexpected keyword argument '{k}'"));
        }
    }
    Ok(())
}

fn path_attr(p: &Path, attr: &str) -> Result<Value, StarlarkError> {
    match attr {
        "basename" => Ok(str_value(
            p.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )),
        "dirname" => Ok(match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => path_value(d),
            _ => Value::None,
        }),
        "exists" => Ok(Value::Bool(p.exists())),
        "is_dir" => Ok(Value::Bool(p.is_dir())),
        "get_child" | "readdir" => Ok(Value::BuiltinFunction(format!("host:method:path.{attr}"))),
        "realpath" => match crate::canonical_no_unc(p) {
            Ok(c) => Ok(path_value(&c)),
            Err(e) => {
                // Reports the first path component that does not exist.
                let mut cur = PathBuf::new();
                let mut bad = p.to_path_buf();
                for c in p.components() {
                    cur.push(c.as_os_str());
                    if cur.symlink_metadata().is_err() {
                        bad = cur.clone();
                        break;
                    }
                }
                err(format!(
                    "{NOFN}[unix_jni.cc:382] {} ({})",
                    bad.display(),
                    errno_text(&e)
                ))
            }
        },
        other => err(format!("'path' value has no field or method '{other}'")),
    }
}

/// Marks an error that Bazel reports as plain `Error: msg` (no `in <function>` part).
const NOFN: &str = "\u{1}NOFN\u{1}";

/// The `Facts` object of `module_ctx.facts`: `Host("Facts", <json>)` with dict-like access.
pub fn facts_value(j: &crate::json::Json) -> Value {
    Value::Host("Facts".into(), j.to_compact())
}

/// The Starlark form of a `Facts` value's JSON. Every `get` / `contains` on a `Facts` object used to
/// parse and convert the whole document again, which made an extension that reads many facts
/// (rules_rs keeps per-crate metadata there) quadratic. The converted value is frozen and sorted,
/// so sharing it between calls is safe.
fn parsed_facts(json: &str) -> Value {
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, Value>>> =
        std::sync::Mutex::new(None);
    {
        let guard = CACHE.lock().unwrap();
        if let Some(v) = guard.as_ref().and_then(|m| m.get(json)) {
            return v.clone();
        }
    }
    let j = str::parse::<crate::json::Json>(json).unwrap_or(crate::json::Json::Null);
    let dict = crate::json::json_to_starlark_facts(&j);
    let mut guard = CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if map.len() >= 16 {
        map.clear();
    }
    map.insert(json.to_string(), dict.clone());
    dict
}

pub(crate) fn facts_op(name: &str, pos: &[Value]) -> Result<Value, StarlarkError> {
    let Some(Value::Host(_, id)) = pos.first() else {
        return err("missing receiver");
    };
    let dict = parsed_facts(id);
    if name.starts_with("debugprint:") {
        return Ok(str_value(format!("Facts({})", dict.repr())));
    }
    let Some(key_val) = pos.get(1) else {
        return err("missing key");
    };
    let Some(Value::String(k)) = pos.get(1) else {
        return if name.starts_with("contains:") {
            Ok(Value::Bool(false))
        } else {
            err(format!("key {} not found in Facts", key_val.repr()))
        };
    };
    let Value::Dict(d) = &dict else {
        return err("invalid facts");
    };
    let found = d
        .lock()
        .unwrap()
        .entries
        .iter()
        .find(|(kk, _)| matches!(kk, Value::String(s) if s == k))
        .map(|(_, v)| v.clone());
    if name.starts_with("contains:") {
        return Ok(Value::Bool(found.is_some()));
    }
    found.ok_or_else(|| {
        StarlarkError(format!(
            "key {} not found in Facts",
            Value::String(k.clone()).repr()
        ))
    })
}

/// `WorkspaceRuleModule`: logs a `repository_ctx` / `module_ctx` operation as a
/// `workspace_log.WorkspaceEvent` (best effort; arguments that don't resolve are left out).
fn log_workspace_event(
    rt: &Arc<Rt>,
    loc: &zel_starlark::Location,
    data: &CtxData,
    member: &str,
    kwr: &BTreeMap<String, Value>,
) {
    use crate::workspace_log::{event, put, write};
    use zel_proto::dynamic::Msg;
    let s = |name: &str| match kwr.get(name) {
        Some(Value::String(v)) => v.clone(),
        _ => String::new(),
    };
    let path = |name: &str| match kwr.get(name) {
        Some(v) => data
            .resolve(rt, v)
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        None => String::new(),
    };
    // `output` defaults to the context's directory when omitted or empty.
    let out_path = || match kwr.get("output") {
        Some(Value::String(o)) if o.is_empty() => data.dir.display().to_string(),
        Some(_) => path("output"),
        None => data.dir.display().to_string(),
    };
    let flag = |name: &str, default: bool| match kwr.get(name) {
        Some(v) => v.is_truthy(),
        None => default,
    };
    let strs = |name: &str| -> Vec<String> {
        match kwr.get(name) {
            Some(Value::String(u)) => vec![u.clone()],
            Some(v) => v.to_string_list(),
            None => Vec::new(),
        }
    };
    let dict = |name: &str| -> Vec<(String, String)> {
        match kwr.get(name) {
            Some(Value::Dict(d)) => d
                .lock()
                .unwrap()
                .entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            _ => Vec::new(),
        }
    };
    let context = match (&data.kind, &data.extension_id) {
        (CtxKind::Module, Some(id)) => format!("module extension {} in {id}", data.name),
        _ => format!("repository @@{}", data.canonical),
    };
    let (kind, details) = match member {
        "execute" => {
            let mut m = Msg::new("workspace_log.ExecuteEvent");
            // Paths and labels are logged as the resolved paths that actually run.
            if let Some(v) = kwr.get("arguments") {
                for item in zel_starlark::eval::builtins::value_to_sequence(v).unwrap_or_default() {
                    match item {
                        Value::String(a) => {
                            m.set_str("arguments", a);
                        }
                        Value::Host(k, p) if k == "path" => {
                            m.set_str("arguments", p);
                        }
                        // Not resolved here: resolving would fetch and watch the label's
                        // repository as a side effect of logging.
                        l @ Value::Label(_) => {
                            m.set_str("arguments", l.to_string());
                        }
                        _ => {}
                    }
                }
            }
            let timeout = match kwr.get("timeout") {
                Some(Value::Int(i)) => i.to_i64().unwrap_or(600),
                _ => 600,
            };
            m.set_int("timeout_seconds", timeout);
            // The environment the process runs with: the client environment plus overrides,
            // where `None` removes a variable.
            let mut env = (*rt.client_env()).clone();
            if let Some(Value::Dict(d)) = kwr.get("environment") {
                for (k, v) in &d.lock().unwrap().entries {
                    if let Value::String(ks) = k {
                        match v {
                            Value::None => {
                                env.remove(ks);
                            }
                            Value::String(vs) => {
                                env.insert(ks.clone(), vs.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
            for (k, v) in &env {
                put(&mut m, "environment", k, v);
            }
            m.set_bool("quiet", flag("quiet", true));
            let wd = match kwr.get("working_directory") {
                Some(Value::String(w)) if !w.is_empty() => path("working_directory"),
                _ => data.dir.display().to_string(),
            };
            m.set_str("output_directory", wd);
            ("execute_event", m)
        }
        "download" => {
            let mut m = Msg::new("workspace_log.DownloadEvent");
            for u in strs("url") {
                m.set_str("url", u);
            }
            m.set_str("output", out_path());
            m.set_str("sha256", s("sha256"));
            m.set_bool("executable", flag("executable", false));
            m.set_str("integrity", s("integrity"));
            ("download_event", m)
        }
        "download_and_extract" => {
            let mut m = Msg::new("workspace_log.DownloadAndExtractEvent");
            for u in strs("url") {
                m.set_str("url", u);
            }
            m.set_str("output", out_path());
            m.set_str("sha256", s("sha256"));
            m.set_str("type", s("type"));
            let strip = if s("strip_prefix").is_empty() {
                s("stripPrefix")
            } else {
                s("strip_prefix")
            };
            m.set_str("strip_prefix", strip);
            m.set_str("integrity", s("integrity"));
            for (k, v) in dict("rename_files") {
                put(&mut m, "rename_files", &k, &v);
            }
            ("download_and_extract_event", m)
        }
        "extract" => {
            let mut m = Msg::new("workspace_log.ExtractEvent");
            m.set_str("archive", path("archive"));
            m.set_str("output", out_path());
            let strip = if s("strip_prefix").is_empty() {
                s("stripPrefix")
            } else {
                s("strip_prefix")
            };
            m.set_str("strip_prefix", strip);
            for (k, v) in dict("rename_files") {
                put(&mut m, "rename_files", &k, &v);
            }
            ("extract_event", m)
        }
        "file" => {
            let mut m = Msg::new("workspace_log.FileEvent");
            m.set_str("path", path("path"));
            m.set_str("content", s("content"));
            m.set_bool("executable", flag("executable", true));
            ("file_event", m)
        }
        "read" => {
            let mut m = Msg::new("workspace_log.ReadEvent");
            m.set_str("path", path("path"));
            ("read_event", m)
        }
        "delete" => {
            let mut m = Msg::new("workspace_log.DeleteEvent");
            m.set_str("path", path("path"));
            ("delete_event", m)
        }
        "patch" => {
            let mut m = Msg::new("workspace_log.PatchEvent");
            m.set_str("patch_file", path("patch_file"));
            m.set_int(
                "strip",
                match kwr.get("strip") {
                    Some(Value::Int(i)) => i.to_i64().unwrap_or(0),
                    _ => 0,
                },
            );
            ("patch_event", m)
        }
        "rename" => {
            let mut m = Msg::new("workspace_log.RenameEvent");
            m.set_str("src", path("src"));
            m.set_str("dst", path("dst"));
            ("rename_event", m)
        }
        "symlink" => {
            let mut m = Msg::new("workspace_log.SymlinkEvent");
            m.set_str("target", path("target"));
            m.set_str("path", path("link_name"));
            ("symlink_event", m)
        }
        "template" => {
            let mut m = Msg::new("workspace_log.TemplateEvent");
            m.set_str("path", path("path"));
            m.set_str("template", path("template"));
            for (k, v) in dict("substitutions") {
                put(&mut m, "substitutions", &k, &v);
            }
            m.set_bool("executable", flag("executable", true));
            ("template_event", m)
        }
        "which" => {
            let mut m = Msg::new("workspace_log.WhichEvent");
            m.set_str("program", s("program"));
            ("which_event", m)
        }
        _ => return,
    };
    write(&event(&loc.to_string(), &context, kind, details));
}

pub(crate) fn dispatch_object(
    rt: &Arc<Rt>,
    ctx: &mut EvalContext,
    name: &str,
    pos: Vec<Value>,
    kw: BTreeMap<String, Value>,
) -> Result<Value, StarlarkError> {
    let kw_names: Vec<String> = kw.keys().cloned().collect();
    let r = dispatch_object_inner(rt, ctx, name, pos, kw);
    // Argument-binding failures caused by a keyword argument (wrong type, unexpected, positional-only) are
    // reported at the enclosing assignment's `=`; everything else at the call.
    let binding_at = |ctx: &EvalContext, msg: &str| -> Option<zel_starlark::Location> {
        let pname = msg
            .split("parameter '")
            .nth(1)
            .and_then(|r| r.split('\'').next());
        let kw_type_error = msg.starts_with("in call to ")
            && msg.contains("got value of type")
            && pname.is_some_and(|p| kw_names.iter().any(|k| k == p));
        let other = msg.contains("got unexpected keyword argument")
            || msg.contains("got named argument for positional-only parameter");
        if kw_type_error || other {
            ctx.assign_stmt_location.clone()
        } else {
            None
        }
    };
    match r {
        Err(e)
            if e.0.starts_with(crate::ctxargs::STALE)
                && name.starts_with("method:")
                && !ctx.last_call_loc.file.is_empty() =>
        {
            let fname = name.rsplit('.').next().unwrap_or("");
            let at = binding_at(ctx, &e.0[crate::ctxargs::STALE.len()..]).unwrap_or_else(|| {
                if ctx.arg_eval_loc.file.is_empty() {
                    ctx.last_call_loc.clone()
                } else {
                    ctx.arg_eval_loc.clone()
                }
            });
            let trace = ctx.thread.format_stack_trace_at(&at);
            Err(StarlarkError(format!(
                "{trace}Error in {fname}: {}",
                &e.0[crate::ctxargs::STALE.len()..]
            )))
        }
        Err(e) if e.0.starts_with(NOFN) && name.starts_with("attr:") => {
            Err(StarlarkError(e.0[NOFN.len()..].to_string()))
        }
        Err(e) if e.0.starts_with(NOFN) && !ctx.last_call_loc.file.is_empty() => {
            let msg = &e.0[NOFN.len()..];
            let at = if msg.ends_with("object is not callable") {
                if let Some(frame) = ctx.thread.frames.last() {
                    frame.location.clone()
                } else {
                    ctx.last_call_loc.clone()
                }
            } else if name.starts_with("method:") && !ctx.attr_loc.file.is_empty() {
                ctx.attr_loc.clone()
            } else {
                ctx.last_call_loc.clone()
            };
            let trace = ctx.thread.format_stack_trace_at(&at);
            Err(StarlarkError(format!("{trace}Error: {msg}")))
        }
        Err(e)
            if name.starts_with("method:")
                && !e.0.contains("Traceback (most recent call last)")
                && !e.0.starts_with("ERROR: ")
                && !ctx.last_call_loc.file.is_empty() =>
        {
            let fname = name.rsplit('.').next().unwrap_or("");
            let at = binding_at(ctx, &e.0).unwrap_or_else(|| ctx.last_call_loc.clone());
            let trace = ctx.thread.format_stack_trace_at(&at);
            Err(StarlarkError(format!("{trace}Error in {fname}: {}", e.0)))
        }
        r => r,
    }
}

fn dispatch_object_inner(
    rt: &Arc<Rt>,
    ctx: &mut EvalContext,
    name: &str,
    pos: Vec<Value>,
    kw: BTreeMap<String, Value>,
) -> Result<Value, StarlarkError> {
    let (is_method, rest) = match (name.strip_prefix("method:"), name.strip_prefix("attr:")) {
        (Some(r), _) => (true, r),
        (_, Some(r)) => (false, r),
        _ => return err("bad object dispatch"),
    };
    let (kind, member) = rest.split_once('.').unwrap_or((rest, ""));
    let Some(Value::Host(_, id)) = pos.first().cloned() else {
        return err("missing receiver");
    };
    let args = &pos[1..];
    if kind == "Facts" {
        if member == "get" {
            if !is_method {
                return Ok(Value::BuiltinFunction("host:method:Facts.get".into()));
            }
            let b = crate::ctxargs::bind_raw("get", "key! default", args, &kw)?;
            let key = b.get("key").cloned().unwrap_or(Value::None);
            let default = b.get("default").cloned().unwrap_or(Value::None);
            if !matches!(key, Value::String(_)) {
                return Ok(default);
            }
            return Ok(facts_op("index:Facts", &[pos[0].clone(), key]).unwrap_or(default));
        }
        return err(format!("'Facts' value has no field or method '{member}'"));
    }
    if kind == "path" {
        let p = PathBuf::from(&id);
        if !is_method {
            return path_attr(&p, member);
        }
        return match member {
            "get_child" => {
                if let Some(k) = kw.keys().next() {
                    return err(format!("get_child() got unexpected keyword argument '{k}'"));
                }
                let mut parts = vec![];
                for a in args {
                    match a {
                        Value::String(s) => parts.push(s.clone()),
                        other => {
                            return err(format!(
                                "at index {}, got {} for 'relative_paths', want string",
                                parts.len(),
                                other.type_name()
                            ))
                        }
                    }
                }
                Ok(path_value(&normalize(&p.join(parts.join("/")))))
            }
            "readdir" => {
                let bound = crate::ctxargs::bind_raw("readdir", "*watch:s", args, &kw)?;
                if !p.is_dir() {
                    return err(format!("can't readdir(), not a directory: {}", p.display()));
                }
                let watch = bound
                    .get("watch")
                    .and_then(|v| v.as_str())
                    .unwrap_or("auto")
                    .to_string();
                match watch.as_str() {
                    "yes" | "no" | "auto" => {}
                    other => {
                        return err(format!(
                        "bad value for 'watch' parameter; want 'yes', 'no', or 'auto', got {other}"
                    ))
                    }
                }
                // Like Bazel, whose `StarlarkPath` belongs to the context that created it, the
                // directory is recorded as an input of the context this thread is running, not
                // of other repositories whose fetch merely overlaps in time (they would otherwise
                // record every directory the python toolchain repo reads while it is created).
                let active: Vec<CtxData> = {
                    let st = rt.state.lock().unwrap();
                    match current_ctx_on_thread(&st.ctxs) {
                        Some(c) => vec![c],
                        None => st.ctxs.iter().flatten().cloned().collect(),
                    }
                };
                for c in &active {
                    maybe_watch_dirents(rt, c, &p, &watch)?;
                }
                let mut names: Vec<String> = std::fs::read_dir(&p)
                    .map_err(|e| {
                        StarlarkError(format!(
                            "java.io.IOException: {} ({})",
                            p.display(),
                            errno_text(&e)
                        ))
                    })?
                    .filter_map(std::result::Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                // Bazel's Unix native directory stream exposes these entries in reverse lexical
                // order for its in-memory repository filesystem.
                names.sort_by(|a, b| b.cmp(a));
                Ok(list_value(
                    names.into_iter().map(|n| path_value(&p.join(n))).collect(),
                ))
            }
            "exists" | "is_dir" | "realpath" | "basename" | "dirname" => {
                let value = path_attr(&p, member)?;
                err(format!(
                    "{NOFN}'{}' object is not callable",
                    value.type_name()
                ))
            }
            other => err(format!("'path' value has no field or method '{other}'")),
        };
    }
    if kind == "pending_download" {
        if member == "wait" {
            if !is_method {
                return Ok(Value::BuiltinFunction(
                    "host:method:pending_download.wait".into(),
                ));
            }
            return wait_pending_download(rt, &id);
        }
        return err(format!(
            "'pending_download' object has no member '{member}'"
        ));
    }
    if kind == "wasm_module" {
        let entry = id.parse::<usize>().ok().and_then(|i| rt.wasm_module(i));
        return match (member, entry) {
            ("path", Some(e)) => Ok(e.path),
            (_, None) => err("invalid wasm_module"),
            (other, _) => err(format!(
                "'wasm_module' value has no field or method '{other}'"
            )),
        };
    }
    if kind == "wasm_exec_result" {
        let r = id.parse::<usize>().ok().and_then(|i| rt.wasm_result(i));
        return match (member, r) {
            ("return_code", Some((c, _, _))) => Ok(int_value(c)),
            ("output", Some((_, o, _))) => Ok(str_value(o)),
            ("error_message", Some((_, _, e))) => Ok(str_value(e)),
            (_, None) => err("invalid wasm_exec_result"),
            (other, _) => err(format!(
                "'wasm_exec_result' value has no field or method '{other}'"
            )),
        };
    }
    if kind == "exec_result" {
        let idx: usize = id.parse().unwrap_or(usize::MAX);
        let Some((code, stdout, stderr)) = rt.exec_result(idx) else {
            return err("invalid exec_result");
        };
        return match member {
            "return_code" => Ok(int_value(code as i64)),
            "stdout" => Ok(str_value(String::from_utf8_lossy(&stdout).into_owned())),
            "stderr" => Ok(str_value(String::from_utf8_lossy(&stderr).into_owned())),
            other => err(format!("'exec_result' object has no attribute '{other}'")),
        };
    }
    if kind != "repository_ctx" && kind != "module_ctx" {
        return err(format!("'{kind}' object has no members"));
    }
    let idx: usize = id.parse().unwrap_or(usize::MAX);
    let data = rt
        .state
        .lock()
        .unwrap()
        .ctxs
        .get(idx)
        .and_then(std::clone::Clone::clone);
    let Some(data) = data else {
        return err("the context object is no longer valid");
    };
    if !is_method {
        return match member {
            "name" if kind != "module_ctx" => Ok(str_value(&data.name)),
            "attr" if kind != "module_ctx" => Ok(data.attr),
            "os" => {
                if crate::workspace_log::enabled() {
                    crate::workspace_log::write(&crate::workspace_log::event(
                        &ctx.call_location,
                        &match (&data.kind, &data.extension_id) {
                            (CtxKind::Module, Some(id)) => {
                                format!("module extension {} in {id}", data.name)
                            }
                            _ => format!("repository @@{}", data.canonical),
                        },
                        "os_event",
                        zel_proto::dynamic::Msg::new("workspace_log.OsEvent"),
                    ));
                }
                Ok(os_value(rt))
            }
            "workspace_root" if kind != "module_ctx" => Ok(path_value(&rt.opts.workspace_root)),
            "original_name" if kind != "module_ctx" => Ok(str_value(&data.original_name)),
            "modules" if kind == "module_ctx" => Ok(data.modules),
            "root_module_has_non_dev_dependency" if kind == "module_ctx" => {
                Ok(Value::Bool(data.root_has_non_dev))
            }
            "facts" if kind == "module_ctx" => Ok(data.facts),
            "is_isolated" if kind == "module_ctx" && rt.opts.isolated_extension_usages => {
                Ok(Value::Bool(data.is_isolated))
            }
            "is_isolated" if kind == "module_ctx" => err(
                "is_isolated is experimental and unavailable without --experimental_isolated_extension_usages",
            ),
            "path"
            | "file"
            | "read"
            | "execute"
            | "download"
            | "download_and_extract"
            | "extract"
            | "which"
            | "getenv"
            | "report_progress" => Ok(Value::BuiltinFunction(format!(
                "host:method:{kind}.{member}"
            ))),
            "load_wasm" | "execute_wasm" if rt.opts.experimental_repository_ctx_execute_wasm => Ok(
                Value::BuiltinFunction(format!("host:method:{kind}.{member}")),
            ),
            "watch" => Ok(Value::BuiltinFunction(format!(
                "host:method:{kind}.{member}"
            ))),
            "delete" | "rename" | "symlink" | "template" | "patch" | "watch_tree"
            | "repo_metadata"
                if kind == "repository_ctx" =>
            {
                Ok(Value::BuiltinFunction(format!(
                    "host:method:{kind}.{member}"
                )))
            }
            "is_dev_dependency" | "extension_metadata" | "tag_sort_key" if kind == "module_ctx" => {
                Ok(Value::BuiltinFunction(format!(
                    "host:method:{kind}.{member}"
                )))
            }
            other => err(format!(
                "{NOFN}'{kind}' value has no field or method '{other}'"
            )),
        };
    }
    let bound = crate::ctxargs::bind(kind, member, args, &kw)?;
    let (args, kw): (&[Value], BTreeMap<String, Value>) = match &bound {
        Some(b) => (&[], b.clone()),
        None => (args, kw),
    };
    // `stripPrefix` is the legacy spelling of `strip_prefix` (used by rules_python).
    let kw_norm: BTreeMap<String, Value> = {
        let mut m = kw.clone();
        if let Some(v) = m.remove("stripPrefix") {
            m.entry("strip_prefix".to_string()).or_insert(v);
        }
        m
    };
    let kwr = &kw_norm;
    if kind == "module_ctx"
        && matches!(
            member,
            "delete" | "template" | "symlink" | "rename" | "patch" | "watch_tree" | "repo_metadata"
        )
    {
        return err(format!(
            "{NOFN}'{kind}' value has no field or method '{member}'"
        ));
    }
    if crate::workspace_log::enabled() {
        log_workspace_event(rt, &ctx.last_call_loc, &data, member, kwr);
    }
    match member {
        "name" | "original_name" => err(format!("{NOFN}'string' object is not callable")),
        "workspace_root" => err(format!("{NOFN}'path' object is not callable")),
        "attr" => err(format!("{NOFN}'struct' object is not callable")),
        "os" => err(format!("{NOFN}'repository_os' object is not callable")),
        "path" => {
            check_ctx_kwargs(member, &kw, &["path"])?;
            let v = args
                .first()
                .or_else(|| kwr.get("path"))
                .ok_or_else(|| StarlarkError("path() missing argument".into()))?;
            let p = data.resolve(rt, v)?;
            Ok(path_value(&p))
        }
        "getenv" => {
            let n = str_arg(args, kwr, 0, "name", "")?;
            let v = rt.client_env().get(&n).cloned();
            data.env_seen.lock().unwrap().insert(n.clone(), v.clone());
            data.record(format!("ENV:{}", escape_input(&n)), v.clone());
            Ok(match (v, kwr.get("default")) {
                (Some(v), _) => str_value(v),
                (None, Some(d)) => d.clone(),
                (None, None) => Value::None,
            })
        }
        "report_progress" => {
            let status = str_arg(args, kwr, 0, "status", "")?;
            let what = if kind == "module_ctx" {
                "Evaluating module extension"
            } else {
                "Fetching repository"
            };
            rt.report_progress(format!("{what} {}; {status}", data.name));
            Ok(Value::None)
        }
        "watch" => {
            let v = kwr.get("path").unwrap();
            let p = data.resolve(rt, v)?;
            maybe_watch(rt, &data, &p, "yes")?;
            Ok(Value::None)
        }
        "watch_tree" => {
            let v = kwr.get("path").unwrap();
            let p = data.resolve(rt, v)?;
            if !p.is_dir() {
                return err(format!(
                    "can't call watch_tree() on non-directory {}",
                    p.display()
                ));
            }
            maybe_watch(rt, &data, &p, "yes")?;
            if let Some(rel) = repo_cache_friendly_path(rt, &data, &p, "yes")? {
                let digest = crate::lockfile::compute_dirtree_digest(&p);
                data.record(format!("DIRTREE:{}", escape_input(&rel)), Some(digest));
            }
            Ok(Value::None)
        }
        "which" => {
            let prog = str_arg(args, kwr, 0, "program", "")?;
            if prog.is_empty() {
                return err("Program argument of which() may not be empty");
            }
            if prog.contains('/') || prog.contains('\\') {
                return err(format!(
                    "Program argument of which() may not contain a / or a \\ ('{prog}' given)"
                ));
            }
            match find_program_on_path(&prog, &rt.client_env(), cfg!(windows)) {
                Some(c) => Ok(path_value(&c)),
                None => Ok(Value::None),
            }
        }
        "read" => {
            let v = kwr.get("path").unwrap();
            let p = data.resolve(rt, v)?;
            let watch = str_arg(args, kwr, 1, "watch", "auto")?;
            maybe_watch(rt, &data, &p, &watch)?;
            if p.is_dir() {
                return err(format!("attempting to read() a directory: {}", p.display()));
            }
            let b = std::fs::read(&p).map_err(|e| {
                StarlarkError(format!(
                    "java.io.FileNotFoundException: {} ({})",
                    p.display(),
                    errno_text(&e)
                ))
            })?;
            Ok(str_value(decode_file_bytes(&b)))
        }
        "file" => {
            let v = kwr.get("path").unwrap();
            let p = data.resolve(rt, v)?;
            data.check_writable(&p)?;
            let content = str_arg(args, kwr, 1, "content", "")?;
            let exec = bool_arg(args, kwr, 2, "executable", true);
            write_file(&p, &encode_file_string(&content), exec)?;
            Ok(Value::None)
        }
        "template" => {
            let v = kwr.get("path").unwrap();
            let p = data.resolve(rt, v)?;
            let tv = kwr.get("template").unwrap();
            let tp = data.resolve(rt, tv)?;
            let subs = match kwr.get("substitutions") {
                Some(d) => dict_str_str(d, "substitutions")?,
                None => vec![],
            };
            if tp.is_dir() {
                return err(format!(
                    "attempting to use a directory as template: {}",
                    tp.display()
                ));
            }
            let watch = str_arg(args, kwr, 4, "watch_template", "auto")?;
            maybe_watch(rt, &data, &tp, &watch)?;
            data.check_writable(&p)?;
            let mut content = std::fs::read(&tp).map_err(|e| {
                StarlarkError(format!(
                    "java.io.FileNotFoundException: {} ({})",
                    tp.display(),
                    errno_text(&e)
                ))
            })?;
            for (k, val) in subs {
                content =
                    replace_bytes(&content, &encode_file_string(&k), &encode_file_string(&val));
            }
            let exec = bool_arg(args, kwr, 3, "executable", true);
            write_file(&p, &content, exec)?;
            Ok(Value::None)
        }
        "delete" => {
            let v = kwr.get("path").unwrap();
            let p = data.resolve(rt, v)?;
            let ignored = if p.starts_with(&data.dir) {
                false
            } else if let Ok(rel) = p.strip_prefix(&rt.opts.workspace_root) {
                let ignore_file = rt.opts.workspace_root.join(".bazelignore");
                match std::fs::read_to_string(&ignore_file) {
                    Ok(contents) => zel_packages::lookup::parse_bazelignore(&contents)
                        .map_err(StarlarkError)?
                        .iter()
                        .any(|prefix| prefix.is_empty() || rel.starts_with(prefix.path_string())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => return err(format!("error reading {}: {e}", ignore_file.display())),
                }
            } else {
                false
            };
            if !p.starts_with(&data.dir) && !ignored {
                return Ok(Value::Bool(false));
            }
            let metadata = match p.symlink_metadata() {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Value::Bool(false))
                }
                Err(e) => {
                    return err(format!(
                        "java.io.IOException: {} ({})",
                        p.display(),
                        errno_text(&e)
                    ))
                }
            };
            let r = if metadata.is_dir() {
                std::fs::remove_dir_all(&p)
            } else if metadata.is_symlink() {
                std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir(&p))
            } else {
                std::fs::remove_file(&p)
            };
            r.map_err(|e| {
                StarlarkError(format!(
                    "java.io.IOException: {} ({})",
                    p.display(),
                    errno_text(&e)
                ))
            })?;
            Ok(Value::Bool(true))
        }
        "rename" => {
            let a = data.resolve(rt, kwr.get("src").unwrap())?;
            let b = data.resolve(rt, kwr.get("dst").unwrap())?;
            data.check_writable(&a)?;
            data.check_writable(&b)?;
            if b.exists() {
                return err(format!(
                    "java.io.IOException: Could not rename {} to {}: already exists",
                    a.display(),
                    b.display()
                ));
            }
            if let Some(par) = b.parent() {
                make_dirs(par)?;
            }
            std::fs::rename(&a, &b).map_err(|e| {
                StarlarkError(format!(
                    "java.io.IOException: Could not rename {} to {}: [unix_jni.cc:638] {} -> {} ({})",
                    a.display(),
                    b.display(),
                    a.display(),
                    b.display(),
                    errno_text(&e)
                ))
            })?;
            Ok(Value::None)
        }
        "symlink" => {
            let from = data.resolve(rt, kwr.get("target").unwrap())?;
            let to = data.resolve(rt, kwr.get("link_name").unwrap())?;
            data.check_writable(&to)?;
            if let Some(par) = to.parent() {
                make_dirs(par)?;
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&from, &to).map_err(|e| {
                    let line = 297;
                    let _ = e.kind() == std::io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(17);
                    StarlarkError(format!(
                        "java.io.IOException: Could not create symlink from {} to {}: [unix_jni.cc:{line}] {} ({})",
                        from.display(),
                        to.display(),
                        to.display(),
                        errno_text(&e)
                    ))
                })?;
                Ok(Value::None)
            }
            #[cfg(windows)]
            {
                if to.symlink_metadata().is_ok() {
                    return Err(StarlarkError(format!(
                        "java.io.IOException: Could not create symlink from {} to {}: (File exists)",
                        from.display(),
                        to.display(),
                    )));
                }
                // Match Bazel's Windows `createSymbolicLink`: use NTFS directory junctions for
                // directories (falling back to `symlink_dir` / `copy_tree`) and copy files
                // directly so callers do not need `SeCreateSymbolicLinkPrivilege`.
                if from.is_dir() {
                    if zel_vfs::create_directory_junction_or_symlink(&from, &to).is_err() {
                        crate::fetch::copy_tree(&from, &to)
                            .map_err(|e| StarlarkError(format!("java.io.IOException: {e}")))?;
                    }
                } else if from.is_file() {
                    std::fs::copy(&from, &to)
                        .map_err(|e| StarlarkError(format!("java.io.IOException: {e}")))?;
                } else if std::os::windows::fs::symlink_file(&from, &to).is_err() {
                    std::fs::write(&to, b"")
                        .map_err(|e| StarlarkError(format!("java.io.IOException: {e}")))?;
                }
                maybe_watch(rt, &data, &from, "auto")?;
                Ok(Value::None)
            }
            #[cfg(all(not(unix), not(windows)))]
            {
                if to.symlink_metadata().is_ok() {
                    return Err(StarlarkError(format!(
                        "java.io.IOException: Could not create symlink from {} to {}: (File exists)",
                        from.display(),
                        to.display(),
                    )));
                }
                if from.is_dir() {
                    crate::fetch::copy_tree(&from, &to)
                        .map_err(|e| StarlarkError(format!("java.io.IOException: {e}")))?;
                } else if from.exists() {
                    std::fs::copy(&from, &to)
                        .map_err(|e| StarlarkError(format!("java.io.IOException: {e}")))?;
                } else {
                    std::fs::write(&to, b"")
                        .map_err(|e| StarlarkError(format!("java.io.IOException: {e}")))?;
                }
                maybe_watch(rt, &data, &from, "auto")?;
                Ok(Value::None)
            }
        }
        "execute" => {
            check_ctx_kwargs(
                member,
                &kw,
                &[
                    "arguments",
                    "timeout",
                    "environment",
                    "quiet",
                    "working_directory",
                ],
            )?;
            // `canExecuteRemotely`: only remotable rules run remotely, and only with an executor.
            let remote = if data.remotable && rt.opts.experimental_repo_remote_exec {
                rt.opts.repo_remote_executor.clone()
            } else {
                None
            };
            // Remote path -> local file of the label arguments, which become inputs.
            let mut remote_inputs: BTreeMap<String, PathBuf> = BTreeMap::new();
            let argv: Vec<String> = {
                let v = kwr.get("arguments").unwrap();
                let items = zel_starlark::eval::builtins::value_to_sequence(v)?;
                let mut out = vec![];
                for (i, item) in items.into_iter().enumerate() {
                    out.push(match item {
                        Value::String(s) => s,
                        Value::Host(k, p) if k == "path" && remote.is_none() => p,
                        Value::Label(l) if remote.is_some() => {
                            let local = data.resolve(rt, &Value::Label(l.clone()))?;
                            let remote_path = label_source_path(&l);
                            remote_inputs.insert(remote_path.clone(), local);
                            remote_path
                        }
                        Value::Label(l) => {
                            data.resolve(rt, &Value::Label(l))?.display().to_string()
                        }
                        _ => {
                            return err(if remote.is_some() {
                                format!("Argument {i} of execute is neither a label nor string.")
                            } else {
                                format!(
                                    "Argument {i} of execute is neither a path, label, nor string."
                                )
                            })
                        }
                    });
                }
                out
            };
            let timeout = match arg(args, kwr, 1, "timeout") {
                Some(Value::Int(i)) => i
                    .to_i64()
                    .ok_or_else(|| StarlarkError("execute timeout is out of range".into()))?,
                _ => 600,
            };
            validate_process_args(&argv, timeout)?;
            let timeout =
                crate::rt::scale_timeout_seconds(timeout, rt.opts.experimental_scale_timeouts);
            let envm = arg(args, kwr, 2, "environment");
            let quiet = bool_arg(args, kwr, 3, "quiet", true);
            let wd = match arg(args, kwr, 4, "working_directory") {
                Some(Value::String(s)) if !s.is_empty() => {
                    data.resolve(rt, &Value::String(s.clone()))?
                }
                _ => data.dir.clone(),
            };
            // `createDirectory(workingDirectory)`: both the context's and the requested directory.
            if data.kind == CtxKind::Module {
                let _ = std::fs::create_dir_all(&data.dir);
            }
            let _ = std::fs::create_dir_all(&wd);
            let mut env = (*rt.client_env()).clone();
            if let Some(Value::Dict(d)) = envm {
                for (k, v) in &d.lock().unwrap().entries {
                    let Value::String(ks) = k else {
                        return err(format!(
                            "got dict<{}, {}> for 'environment', want dict<string, unknown>",
                            k.type_name(),
                            v.type_name()
                        ));
                    };
                    match v {
                        Value::None => {
                            env.remove(ks);
                        }
                        Value::String(vs) => {
                            env.insert(ks.clone(), vs.clone());
                        }
                        other => {
                            return err(format!(
                                "environment values must be strings or None, got {}",
                                other.repr()
                            ))
                        }
                    }
                }
            }
            let (code, out, errs) = if let Some(executor) = remote {
                // `executeRemotely`: only the explicit `environment` is sent (no client
                // environment, and no way to unset a variable).
                let mut remote_env = BTreeMap::new();
                if let Some(Value::Dict(d)) = envm {
                    for (k, v) in &d.lock().unwrap().entries {
                        if let (Value::String(k), Value::String(v)) = (k, v) {
                            remote_env.insert(k.clone(), v.clone());
                        }
                    }
                }
                let working_directory = match arg(args, kwr, 4, "working_directory") {
                    Some(Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                let o = executor
                    .execute(
                        &argv,
                        &remote_inputs,
                        &data.exec_properties,
                        &remote_env,
                        &working_directory,
                        std::time::Duration::from_secs(timeout.max(0) as u64),
                    )
                    .map_err(StarlarkError)?;
                (o.exit_code, o.stdout, o.stderr)
            } else {
                run_process(&argv, &wd, &env, timeout)?
            };
            if !quiet {
                if !out.is_empty() {
                    rt.info(
                        String::from_utf8_lossy(&out)
                            .trim_end_matches('\n')
                            .to_string(),
                    );
                }
                if !errs.is_empty() {
                    rt.info(
                        String::from_utf8_lossy(&errs)
                            .trim_end_matches('\n')
                            .to_string(),
                    );
                }
            }
            let idx = rt.register_exec_result(code, out, errs);
            Ok(Value::Host("exec_result".into(), idx.to_string()))
        }
        "download" | "download_and_extract" => {
            let extract_after = member == "download_and_extract";
            let ident = format!("repository @@{}", data.canonical);
            let mut strip_prefix = String::new();
            let mut strip_components = 0i64;
            if extract_after {
                strip_prefix = renamed_strip_prefix(
                    member,
                    &str_arg(&[], kwr, 99, "strip_prefix", "")?,
                    &str_arg(&[], kwr, 99, "stripPrefix", "")?,
                )?;
                strip_components = int_arg(kwr, "strip_components");
                validate_stripping(member, &strip_prefix, strip_components)?;
            }
            let auth = parse_auth(kwr.get("auth"))?;
            let headers = parse_headers(kwr.get("headers"))?;
            let allow_fail = bool_arg(&[], kwr, 99, "allow_fail", false);
            let sha256 = str_arg(&[], kwr, 99, "sha256", "")?;
            let integrity = str_arg(&[], kwr, 99, "integrity", "")?;
            let urls = get_urls(
                kwr.get("url").unwrap(),
                !allow_fail,
                !sha256.is_empty() || !integrity.is_empty(),
            )?;
            if !sha256.is_empty() && !integrity.is_empty() {
                return err("Expected either 'sha256' or 'integrity', but not both");
            }
            let (sha256, integrity, deferred) =
                match crate::download::request_checksum(&sha256, &integrity) {
                    Ok(_) => (sha256, integrity, None),
                    Err(e) => (
                        String::new(),
                        String::new(),
                        Some(format!("Checksum error in {ident}: {e}")),
                    ),
                };
            let rename_files: Vec<(String, String)> = match kwr.get("rename_files") {
                Some(d) if extract_after => dict_str_str(d, "rename_files")?,
                _ => vec![],
            };
            let canonical_id = str_arg(&[], kwr, 99, "canonical_id", "")?;
            let output = match kwr.get("output") {
                Some(v) => data.resolve(rt, v)?,
                None => data.dir.clone(),
            };
            data.check_writable(&output)?;
            let executable = bool_arg(&[], kwr, 99, "executable", false);
            let block = bool_arg(&[], kwr, 99, "block", true);
            let type_suffix = kwr
                .get("type")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from);
            let mut pre_err: Option<String> = None;
            let (target, tmp_dir) = if extract_after {
                make_dirs(&output)?;
                let tmp = make_temp_dir(&output)?;
                let mut fname = urls
                    .first()
                    .and_then(|u| u.rsplit('/').next())
                    .unwrap_or("archive")
                    .split('?')
                    .next()
                    .unwrap_or("archive")
                    .to_string();
                if fname.is_empty() {
                    fname = "archive".into();
                }
                if let Some(t) = &type_suffix {
                    fname = format!("{fname}.{t}");
                }
                (tmp.join(fname), Some(tmp))
            } else {
                if let Some(par) = output.parent() {
                    if let Err(e) = make_dirs(par) {
                        pre_err = Some(e.0);
                    }
                }
                (output.clone(), None)
            };
            let req = DownloadRequest {
                urls: urls.clone(),
                output: target.clone(),
                sha256,
                integrity,
                headers,
                auth,
                executable: if extract_after { false } else { executable },
                canonical_id,
                context: urls.first().cloned().unwrap_or_default(),
                archive_type: type_suffix.unwrap_or_default(),
                // Only extracted archives are never touched by the rule afterwards.
                may_hardlink: extract_after,
            };
            let extract_opts = if extract_after {
                Some(ExtractOptions {
                    strip_prefix: (!strip_prefix.is_empty()).then_some(strip_prefix),
                    strip_components: strip_components.max(0) as usize,
                    add_prefix: String::new(),
                    rename_files: rename_files.into_iter().collect(),
                    archive_type: None,
                    allow_absolute: true,
                })
            } else {
                None
            };
            let downloader = rt.downloader();
            let pd = PendingDownload {
                owner: idx,
                receiver: None,
                output,
                target: target.clone(),
                allow_fail,
                extract_after,
                tmp_dir,
                extract_opts,
                deferred,
                canonical: data.canonical.clone(),
                urls,
                report_cache_hit: data.kind == CtxKind::Repository,
            };
            if !block {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let r = match pre_err {
                        Some(e) => (Err(e), vec![]),
                        None => {
                            let _ = crate::download::take_warnings();
                            let r = downloader.download(&req);
                            (r, crate::download::take_warnings())
                        }
                    };
                    let _ = tx.send(r);
                });
                let token = register_pending_download(
                    rt,
                    PendingDownload {
                        receiver: Some(rx),
                        ..pd
                    },
                );
                return Ok(Value::Host(
                    "pending_download".into(),
                    format!("{}|{}", token, target.display()),
                ));
            }
            let _ = crate::download::take_warnings();
            let r = match pre_err {
                Some(e) => Err(e),
                None => downloader.download(&req),
            };
            let warnings = crate::download::take_warnings();
            finish_download(rt, pd, r, warnings)
        }
        "extract" => {
            let strip_prefix = renamed_strip_prefix(
                "extract",
                &str_arg(&[], kwr, 99, "strip_prefix", "")?,
                &str_arg(&[], kwr, 99, "stripPrefix", "")?,
            )?;
            let strip_components = int_arg(kwr, "strip_components");
            validate_stripping("extract", &strip_prefix, strip_components)?;
            let a = data.resolve(rt, kwr.get("archive").unwrap())?;
            if a.symlink_metadata().is_err() && !a.exists() {
                return err(format!("Archive path '{}' does not exist.", a.display()));
            }
            if a.is_dir() {
                return err(format!(
                    "attempting to extract a directory: {}",
                    a.display()
                ));
            }
            let watch = str_arg(&[], kwr, 99, "watch_archive", "auto")?;
            maybe_watch(rt, &data, &a, &watch)?;
            let output = match kwr.get("output") {
                Some(v) => data.resolve(rt, v)?,
                None => data.dir.clone(),
            };
            data.check_writable(&output)?;
            let rename_files = match kwr.get("rename_files") {
                Some(d) => dict_str_str(d, "rename_files")?,
                None => vec![],
            };
            let archive_type = kwr
                .get("type")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from);
            let opts = ExtractOptions {
                strip_prefix: (!strip_prefix.is_empty()).then_some(strip_prefix),
                strip_components: strip_components.max(0) as usize,
                add_prefix: String::new(),
                rename_files: rename_files.into_iter().collect(),
                archive_type,
                allow_absolute: true,
            };
            let _ = std::fs::create_dir_all(&output);
            extract(&a, &output, &opts)
                .map_err(|e| StarlarkError(java_extract_error(&a, &output, e)))?;
            Ok(Value::None)
        }
        "patch" => {
            let pf = data.resolve(
                rt,
                args.first()
                    .or_else(|| kwr.get("patch_file"))
                    .ok_or_else(|| StarlarkError("patch() missing patch_file".into()))?,
            )?;
            let strip = match arg(args, kwr, 1, "strip") {
                Some(Value::Int(i)) => i
                    .to_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| {
                        StarlarkError(format!(
                            "in call to patch(), parameter 'strip' got {i}, want value in signed 32-bit int range"
                        ))
                    })? as i64,
                _ => 0,
            };
            let watch = str_arg(&[], kwr, 99, "watch_patch", "auto")?;
            maybe_watch(rt, &data, &pf, &watch)?;
            let base = match arg(args, kwr, usize::MAX, "directory") {
                None => data.dir.clone(),
                Some(Value::String(d)) if d.is_empty() => data.dir.clone(),
                Some(d) => data.resolve(rt, d)?,
            };
            data.check_writable(&base)?;
            s_err(apply_patch(&base, &pf, strip, &rt.client_env()))?;
            Ok(Value::None)
        }
        "is_dev_dependency" => {
            let tag = args.first().or_else(|| kwr.get("tag"));
            match tag {
                Some(Value::Struct(s)) => {
                    let is_dev = rt
                        .state
                        .lock()
                        .unwrap()
                        .tag_meta
                        .get(&(Arc::as_ptr(s) as usize))
                        .map(|m| m.dev_dependency)
                        .unwrap_or_else(|| {
                            s.fields
                                .get("_dev_dependency")
                                .map(zel_starlark::Value::is_truthy)
                                .unwrap_or(false)
                        });
                    Ok(Value::Bool(is_dev))
                }
                _ => err("is_dev_dependency() expects a tag"),
            }
        }
        "copy" => err(format!(
            "{NOFN}'{kind}' value has no field or method 'copy'"
        )),
        "_unused_copy" => {
            let src_path = data.resolve(rt, kwr.get("src").unwrap())?;
            let dst_path = data.resolve(rt, kwr.get("dst").unwrap())?;
            let exec = bool_arg(&[], kwr, 99, "executable", true);
            let watch = str_arg(&[], kwr, 99, "watch_src", "auto")?;
            maybe_watch(rt, &data, &src_path, &watch)?;
            data.check_writable(&dst_path)?;
            let wrap_io = |e: String| {
                StarlarkError(format!(
                    "java.io.IOException: Could not copy {} to {}: {e}",
                    src_path.display(),
                    dst_path.display()
                ))
            };
            let wrap_eval = |e: String| {
                StarlarkError(format!(
                    "Could not copy {} to {}: {e}",
                    src_path.display(),
                    dst_path.display()
                ))
            };
            if let Some(par) = dst_path.parent() {
                make_dirs(par).map_err(|e| {
                    wrap_io(e.0.trim_start_matches("java.io.IOException: ").to_string())
                })?;
            }
            fn copy_file(src: &Path, dst: &Path, exec: bool) -> Result<(), (bool, String)> {
                if dst.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false) {
                    return Err((false, format!("{} is a directory", dst.display())));
                }
                let _ = std::fs::remove_file(dst);
                std::fs::copy(src, dst)
                    .map_err(|e| (true, format!("{} ({})", src.display(), errno_text(&e))))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        dst,
                        std::fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }),
                    );
                }
                let _ = exec;
                Ok(())
            }
            fn create_copy_dir(dir: &Path) -> Result<(), (bool, String)> {
                match dir.symlink_metadata() {
                    Err(_) => std::fs::create_dir(dir)
                        .map_err(|e| (true, format!("{} ({})", dir.display(), errno_text(&e)))),
                    Ok(m) if m.file_type().is_symlink() => {
                        Err((false, format!("{} is a symlink", dir.display())))
                    }
                    Ok(m) if !m.is_dir() => {
                        Err((false, format!("{} is not a directory", dir.display())))
                    }
                    Ok(_) => Ok(()),
                }
            }
            fn copy_tree(
                src: &Path,
                dst: &Path,
                dst_root: &Path,
                exec: bool,
                anc: &mut Vec<PathBuf>,
            ) -> Result<(), (bool, String)> {
                if src.starts_with(dst_root) || dst_root.starts_with(src) {
                    return Err((
                        false,
                        format!("{} and {} overlap", src.display(), dst_root.display()),
                    ));
                }
                if anc.contains(&src.to_path_buf()) {
                    return Err((
                        false,
                        format!("{} is part of a symlink cycle", src.display()),
                    ));
                }
                anc.push(src.to_path_buf());
                let mut names: Vec<String> = std::fs::read_dir(src)
                    .map_err(|e| (true, format!("{} ({})", src.display(), errno_text(&e))))?
                    .filter_map(std::result::Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                for n in names {
                    let mut sc = src.join(&n);
                    let dc = dst.join(&n);
                    let md = sc
                        .symlink_metadata()
                        .map_err(|e| (true, format!("{} ({})", sc.display(), errno_text(&e))))?;
                    let is_dir;
                    if md.file_type().is_symlink() {
                        let real = crate::canonical_no_unc(&sc).map_err(|_| {
                            (false, format!("{} is a dangling symlink", sc.display()))
                        })?;
                        is_dir = real.is_dir();
                        sc = real;
                    } else {
                        is_dir = md.is_dir();
                    }
                    if is_dir {
                        create_copy_dir(&dc)?;
                        copy_tree(&sc, &dc, dst_root, exec, anc)?;
                    } else {
                        copy_file(&sc, &dc, exec)?;
                    }
                }
                anc.pop();
                Ok(())
            }
            let r = if src_path.is_dir() {
                create_copy_dir(&dst_path).and_then(|_| {
                    let real_src = crate::canonical_no_unc(&src_path).unwrap_or(src_path.clone());
                    let real_dst = crate::canonical_no_unc(&dst_path).unwrap_or(dst_path.clone());
                    copy_tree(&real_src, &dst_path, &real_dst, exec, &mut vec![])
                })
            } else {
                copy_file(&src_path, &dst_path, exec)
            };
            r.map_err(|(io, m)| if io { wrap_io(m) } else { wrap_eval(m) })?;
            Ok(Value::None)
        }
        "tag_sort_key" if kind == "module_ctx" => {
            let tag = arg(args, kwr, 0, "tag")
                .ok_or_else(|| StarlarkError("tag_sort_key() missing 'tag'".into()))?;
            match tag {
                Value::Struct(s) => {
                    if let Some(m) = rt
                        .state
                        .lock()
                        .unwrap()
                        .tag_meta
                        .get(&(Arc::as_ptr(s) as usize))
                    {
                        let (g, t) = m.sort_key;
                        Ok(Value::Tuple(vec![
                            Value::Int(g.into()),
                            Value::Int(t.into()),
                        ]))
                    } else if let Some(sk) = s.fields.get("_sort_key") {
                        Ok(sk.clone())
                    } else {
                        err("tag_sort_key() expects a tag object")
                    }
                }
                _ => err("tag_sort_key() expects a tag object"),
            }
        }
        "load_wasm" => {
            if !rt.opts.experimental_repository_ctx_execute_wasm {
                return err("'repository_ctx' value has no field or method 'load_wasm' (use --experimental_repository_ctx_execute_wasm to enable it)");
            }
            let path_val = arg(args, kwr, 0, "path")
                .ok_or_else(|| StarlarkError("load_wasm() missing 'path'".into()))?;
            let alloc_fn = str_arg(args, kwr, 2, "allocate_fn", "allocate")?;
            let watch = str_arg(&[], kwr, 99, "watch", "auto")?;
            let p = data.resolve(rt, path_val)?;
            maybe_watch(rt, &data, &p, &watch)?;
            if !p.exists() {
                return err(format!("load_wasm(): file not found: {}", p.display()));
            }
            let content = std::fs::read(&p).map_err(|e| {
                StarlarkError(format!("load_wasm(): error reading {}: {e}", p.display()))
            })?;
            let mut parser = crate::wasm::Parser::new(&content);
            let module = parser.parse_module().map_err(StarlarkError)?;
            if !module
                .exports
                .iter()
                .any(|e| e.name == alloc_fn && e.kind == crate::wasm::ExportKind::Func)
            {
                return err(format!(
                    "WebAssembly module doesn't contain an export named \"{alloc_fn}\""
                ));
            }
            let idx = rt.register_wasm_module(crate::rt::WasmModuleEntry {
                path: path_value(&p),
                module: Arc::new(module),
                allocate_fn: alloc_fn,
            });
            Ok(Value::Host("wasm_module".into(), idx.to_string()))
        }
        "execute_wasm" => {
            if !rt.opts.experimental_repository_ctx_execute_wasm {
                return err("'repository_ctx' value has no field or method 'execute_wasm' (use --experimental_repository_ctx_execute_wasm to enable it)");
            }
            let module_arg = arg(args, kwr, 0, "module")
                .ok_or_else(|| StarlarkError("execute_wasm() missing 'module'".into()))?;
            let func_name = str_arg(args, kwr, 1, "function", "")?;
            let input_str = str_arg(args, kwr, 2, "input", "")?;
            let timeout_secs = match kwr.get("timeout") {
                Some(Value::Int(i)) => i.to_i64().unwrap_or(i64::MAX),
                None | Some(Value::None) => 600,
                Some(other) => {
                    return err(format!(
                        "execute_wasm(): for timeout, got {}, want int",
                        other.type_name()
                    ))
                }
            };
            let mem_limit = match kwr.get("memory_limit").or_else(|| args.get(4)) {
                Some(Value::Int(i)) => {
                    let n = i.to_i64().unwrap_or(i64::MAX);
                    if n < 0 {
                        return err(format!(
                            "execute_wasm(): memory_limit must not be negative, got {n}"
                        ));
                    }
                    usize::try_from(n).unwrap_or(usize::MAX)
                }
                None | Some(Value::None) => 64 * 1024 * 1024,
                Some(other) => {
                    return err(format!(
                        "execute_wasm(): for memory_limit, got {}, want int",
                        other.type_name()
                    ))
                }
            };

            // A `wasm_module` carries its parsed module; a path is read and parsed here.
            let (module, alloc_fn) = match module_arg {
                Value::Host(k, id) if k == "wasm_module" => {
                    let entry = id
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| rt.wasm_module(i))
                        .ok_or_else(|| StarlarkError("invalid wasm_module".into()))?;
                    ((*entry.module).clone(), entry.allocate_fn)
                }
                other => {
                    let watch = str_arg(&[], kwr, 99, "watch", "auto")?;
                    let p = data.resolve(rt, other)?;
                    maybe_watch(rt, &data, &p, &watch)?;
                    if !p.exists() {
                        return err(format!("execute_wasm(): file not found: {}", p.display()));
                    }
                    let content = std::fs::read(&p).map_err(|e| {
                        StarlarkError(format!(
                            "execute_wasm(): error reading {}: {e}",
                            p.display()
                        ))
                    })?;
                    let mut parser = crate::wasm::Parser::new(&content);
                    match parser.parse_module() {
                        Ok(m) => (m, "allocate".to_string()),
                        Err(e) => {
                            let idx = rt.register_wasm_result((
                                -1,
                                String::new(),
                                format!("Error parsing WebAssembly module: {e}"),
                            ));
                            return Ok(Value::Host("wasm_exec_result".into(), idx.to_string()));
                        }
                    }
                }
            };

            let result = if timeout_secs <= 0 {
                (
                    -1,
                    String::new(),
                    format!("Error executing {func_name}: timed out"),
                )
            } else {
                crate::wasm::run_wasm_module(
                    module,
                    &func_name,
                    &input_str,
                    &alloc_fn,
                    mem_limit,
                    Some(std::time::Duration::from_secs(timeout_secs as u64)),
                )
            };
            let idx = rt.register_wasm_result(result);
            Ok(Value::Host("wasm_exec_result".into(), idx.to_string()))
        }
        "repo_metadata" if kind == "repository_ctx" => {
            let reproducible = bool_arg(args, kwr, 0, "reproducible", false);
            let attrs = arg(args, kwr, 1, "attrs_for_reproducibility").unwrap_or(&Value::None);
            let has_attrs = match attrs {
                Value::Dict(d) => !d.lock().unwrap().entries.is_empty(),
                _ => false,
            };
            if reproducible && has_attrs {
                return err(
                    "attrs_for_reproducibility can only be specified if reproducible is False",
                );
            }
            let mut state = rt.state.lock().unwrap();
            let id = state.repo_metadata.len();
            state.repo_metadata.push((reproducible, attrs.clone()));
            Ok(Value::Host("repo_metadata".into(), id.to_string()))
        }
        "extension_metadata" if kind == "module_ctx" => {
            rt.host_dispatch(ctx, "extension_metadata", args.to_vec(), kw)
        }
        other => err(format!(
            "{NOFN}'{kind}' value has no field or method '{other}'"
        )),
    }
}

/// `strerror`-style text of an I/O error (without Rust's " (os error N)" suffix).
fn errno_text(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error ") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// Start of the private-use block that carries bytes which are not valid UTF-8.
use zel_starlark::eval::builtins::string_methods::RAW_BYTE_BASE;

/// Decodes file bytes for `rctx.read()`. Valid UTF-8 passes through; every byte that is not part of a
/// valid sequence becomes `U+F700 + byte` so that [`encode_file_string`] restores the exact bytes
/// (Bazel keeps raw bytes as ISO-8859-1 chars, which Rust strings cannot round-trip next to Unicode).
fn decode_file_bytes(mut b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    loop {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let (good, rest) = b.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(good).unwrap());
                let bad = e.error_len().unwrap_or(rest.len());
                for &c in &rest[..bad] {
                    out.push(char::from_u32(RAW_BYTE_BASE + c as u32).unwrap());
                }
                b = &rest[bad..];
            }
        }
    }
}

/// Inverse of [`decode_file_bytes`] for `rctx.file()` / `rctx.template()`.
fn encode_file_string(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        let cp = ch as u32;
        if (RAW_BYTE_BASE + 0x80..=RAW_BYTE_BASE + 0xFF).contains(&cp) {
            out.push((cp - RAW_BYTE_BASE) as u8);
        } else {
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

fn is_path_entry_absolute(d: &str, is_windows: bool) -> bool {
    if d.is_empty() {
        return false;
    }
    if Path::new(d).is_absolute() {
        return true;
    }
    if is_windows {
        let b = d.as_bytes();
        if b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\')
        {
            return true;
        }
        if d.starts_with("\\\\") {
            return true;
        }
    }
    false
}

pub(crate) fn find_program_on_path(
    prog: &str,
    env: &BTreeMap<String, String>,
    is_windows: bool,
) -> Option<PathBuf> {
    let trimmed = prog.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_env = env
        .get("PATH")
        .map(String::as_str)
        .or_else(|| {
            is_windows
                .then(|| {
                    env.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                        .map(|(_, v)| v.as_str())
                })
                .flatten()
        })
        .unwrap_or_default();
    let sep = if is_windows { ';' } else { ':' };
    let dirs: Vec<&str> = path_env
        .split(sep)
        .filter(|d| is_path_entry_absolute(d, is_windows))
        .collect();
    if dirs.is_empty() {
        return None;
    }
    let find_in_dirs = |candidate_name: &str| -> Option<PathBuf> {
        for d in &dirs {
            let c = Path::new(d).join(candidate_name);
            if c.is_file() && (is_windows || is_executable(&c)) {
                return Some(c);
            }
        }
        None
    };

    // Pass 1: exact `program` across PATH (`StarlarkBaseExternalContext.findCommandOnPath`).
    if let Some(p) = find_in_dirs(trimmed) {
        return Some(p);
    }
    if !is_windows {
        return None;
    }

    // Pass 2: `program + ".exe"` (`OsUtils.executableExtension()` on Windows).
    let lower_prog = trimmed.to_ascii_lowercase();
    if !lower_prog.ends_with(".exe") {
        if let Some(p) = find_in_dirs(&format!("{trimmed}.exe")) {
            return Some(p);
        }
        if let Some(p) = find_in_dirs(&format!("{trimmed}.EXE")) {
            return Some(p);
        }
    }

    // Pass 3: remaining `PATHEXT` extensions (e.g. `.cmd`, `.bat`, `.com`) when no explicit match succeeded.
    let pathext = env
        .get("PATHEXT")
        .map(String::as_str)
        .or_else(|| {
            env.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("PATHEXT"))
                .map(|(_, v)| v.as_str())
        })
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    for raw_ext in pathext.split(';') {
        let raw_ext = raw_ext.trim();
        if raw_ext.is_empty() {
            continue;
        }
        let ext = if raw_ext.starts_with('.') {
            raw_ext.to_string()
        } else {
            format!(".{raw_ext}")
        };
        let ext_lower = ext.to_ascii_lowercase();
        if ext_lower == ".exe" || lower_prog.ends_with(&ext_lower) {
            continue;
        }
        if let Some(p) = find_in_dirs(&format!("{trimmed}{ext_lower}")) {
            return Some(p);
        }
        if ext != ext_lower {
            if let Some(p) = find_in_dirs(&format!("{trimmed}{ext}")) {
                return Some(p);
            }
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        true
    }
}

fn replace_bytes(hay: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return hay.to_vec();
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

/// Casts a dict argument to `dict<string, string>` entries (`Dict.cast` semantics).
fn dict_str_str(v: &Value, what: &str) -> Result<Vec<(String, String)>, StarlarkError> {
    let Value::Dict(d) = v else {
        return err(format!("got {} for '{what}', want dict", v.type_name()));
    };
    let mut out = vec![];
    for (k, val) in &d.lock().unwrap().entries {
        let Value::String(ks) = k else {
            return err(format!(
                "got dict<{}, ?> for '{what}', want dict<string, string>",
                k.type_name()
            ));
        };
        let Value::String(vs) = val else {
            return err(format!(
                "got dict<string, {}> for '{what}', want dict<string, string>",
                val.type_name()
            ));
        };
        out.push((ks.clone(), vs.clone()));
    }
    Ok(out)
}

/// `mkdir -p` with Bazel's IOException wording.
fn make_dirs(dir: &Path) -> Result<(), StarlarkError> {
    if dir.is_dir() {
        return Ok(());
    }
    // An existing non-directory component yields "<path> (File exists)".
    let mut cur = PathBuf::new();
    for c in dir.components() {
        cur.push(c.as_os_str());
        if let Ok(m) = cur.symlink_metadata() {
            if !(m.is_dir() || m.file_type().is_symlink() && cur.is_dir()) {
                return err(format!(
                    "java.io.IOException: {} (File exists)",
                    cur.display()
                ));
            }
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| {
        StarlarkError(format!(
            "java.io.IOException: {} ({})",
            dir.display(),
            errno_text(&e)
        ))
    })
}

/// `RepoRecordedInput.escape`.
pub fn escape_input(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(' ', "\\s")
}

/// A recorded input in marker/lockfile syntax: `<input> <escaped value>` (`\0` = null).
pub fn format_recorded(input: &str, value: Option<&str>) -> String {
    format!(
        "{input} {}",
        value.map(escape_input).unwrap_or_else(|| "\\0".to_string())
    )
}

impl CtxData {
    /// `recordInputWithValue`: the first value recorded for an input wins.
    pub fn record(&self, input: String, value: Option<String>) {
        let mut r = self.rec.lock().unwrap();
        if !r.iter().any(|(i, _)| *i == input) {
            r.push((input, value));
        }
    }
}

/// `toRepoCacheFriendlyPath`: `Ok(None)` when the path is not to be watched.
fn repo_cache_friendly_path(
    rt: &Rt,
    data: &CtxData,
    p: &Path,
    mode: &str,
) -> Result<Option<String>, StarlarkError> {
    if mode == "no" {
        return Ok(None);
    }
    if p.starts_with(&data.dir) {
        if mode == "auto" {
            return Ok(None);
        }
        return err("attempted to watch path under working directory");
    }
    let real = |x: &Path| crate::canonical_no_unc(x).unwrap_or_else(|_| x.to_path_buf());
    let ws = &rt.opts.workspace_root;
    for w in [ws.clone(), real(ws)] {
        if let Ok(rel) = p.strip_prefix(&w) {
            return Ok(Some(format!("@@//{}", rel.display())));
        }
    }
    let ext = rt.external_dir();
    for e in [ext.clone(), real(&ext)] {
        if let Ok(rel) = p.strip_prefix(&e) {
            let mut comps = rel.components();
            if let Some(first) = comps.next() {
                let rest: PathBuf = comps.collect();
                return Ok(Some(format!(
                    "@@{}//{}",
                    first.as_os_str().to_string_lossy(),
                    rest.display()
                )));
            }
        }
    }
    if data.kind == CtxKind::Module {
        if mode == "auto" {
            return Ok(None);
        }
        return err(
            "attempted to watch path outside workspace, but it's prohibited in the current context",
        );
    }
    Ok(Some(p.display().to_string()))
}

/// `maybeWatch`: validates `watch`, rejects explicit watches under the working directory and
/// records a `FILE:` input (`DIR`, `ENOENT` or the content digest).
fn maybe_watch(rt: &Rt, data: &CtxData, p: &Path, mode: &str) -> Result<(), StarlarkError> {
    match mode {
        "yes" | "no" | "auto" => {}
        other => {
            return err(format!(
                "bad value for 'watch' parameter; want 'yes', 'no', or 'auto', got {other}"
            ))
        }
    }
    let Some(rel) = repo_cache_friendly_path(rt, data, p, mode)? else {
        return Ok(());
    };
    let value = match std::fs::metadata(p) {
        Ok(meta) if meta.is_dir() => "DIR".to_string(),
        Ok(_) => match std::fs::read(p) {
            Ok(b) => crate::hash::sha256_hex(&b),
            Err(e) => {
                return err(format!(
                    "java.io.IOException: {} ({})",
                    p.display(),
                    errno_text(&e)
                ))
            }
        },
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            "ENOENT".to_string()
        }
        Err(e) => {
            return err(format!(
                "java.io.IOException: {} ({})",
                p.display(),
                errno_text(&e)
            ))
        }
    };
    data.record(format!("FILE:{}", escape_input(&rel)), Some(value));
    Ok(())
}

/// `maybeWatchDirents`: records `FILE:` (type) and `DIRENTS:` (digest of the sorted entry names).
fn maybe_watch_dirents(rt: &Rt, data: &CtxData, p: &Path, mode: &str) -> Result<(), StarlarkError> {
    let Some(rel) = repo_cache_friendly_path(rt, data, p, mode)? else {
        return Ok(());
    };
    maybe_watch(rt, data, p, mode)?;
    let names = crate::lockfile::dirent_names(p, &rt.opts.workspace_root, &rt.opts.output_base);
    data.record(
        format!("DIRENTS:{}", escape_input(&rel)),
        Some(
            crate::hash::Fingerprint::new()
                .add_strings(&names)
                .hex_digest(),
        ),
    );
    Ok(())
}

/// `DirectoryTreeDigestValue`: delegates to [`crate::lockfile::compute_dirtree_digest`].
#[cfg(test)]
pub(crate) fn compute_dirtree_digest(p: &Path) -> Result<String, std::io::Error> {
    match crate::lockfile::compute_dirtree_digest(p).as_str() {
        "ENOENT" => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        "NOT_DIR" => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        digest => Ok(digest.to_string()),
    }
}

fn write_file(p: &Path, content: &[u8], exec: bool) -> Result<(), StarlarkError> {
    if let Some(par) = p.parent() {
        make_dirs(par)?;
    }
    // `Path.delete()`: removes an existing file or empty directory; a non-empty directory fails.
    if let Ok(m) = p.symlink_metadata() {
        if m.is_dir() {
            if let Err(e) = std::fs::remove_dir(p) {
                return err(format!(
                    "java.io.IOException: [unix_jni.cc:660] {} ({})",
                    p.display(),
                    errno_text(&e)
                ));
            }
        } else {
            let _ = std::fs::remove_file(p);
        }
    }
    std::fs::write(p, content).map_err(|e| {
        StarlarkError(format!(
            "java.io.IOException: {} ({})",
            p.display(),
            errno_text(&e)
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            p,
            std::fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }),
        );
    }
    let _ = exec;
    Ok(())
}

/// The path of the file of `label` relative to the (remote) input root:
/// `PackageIdentifier.getSourceRoot().getRelative(name)`.
fn label_source_path(l: &zel_cmdline::Label) -> String {
    let repo = l.repository().name().to_string();
    let mut parts: Vec<String> = Vec::new();
    if !repo.is_empty() {
        parts.push(format!("external/{repo}"));
    }
    let pkg = l.package_name().to_string();
    if !pkg.is_empty() {
        parts.push(pkg);
    }
    parts.push(l.name().to_string());
    parts.join("/")
}

fn validate_process_args(argv: &[String], timeout_secs: i64) -> Result<(), StarlarkError> {
    if argv.is_empty() {
        return err("execute requires at least one argument");
    }
    if timeout_secs <= 0 {
        return err("execute timeout must be greater than zero");
    }
    Ok(())
}

fn spawn_failure(argv: &[String], e: &std::io::Error) -> (i32, Vec<u8>, Vec<u8>) {
    (
        1,
        vec![],
        format!(
            "src/main/tools/process-wrapper-legacy.cc:80: \"execvp({}, ...)\": {}\n",
            argv[0],
            errno_text(e)
        )
        .into_bytes(),
    )
}

pub fn run_process(
    argv: &[String],
    wd: &Path,
    env: &BTreeMap<String, String>,
    timeout_secs: i64,
) -> Result<(i32, Vec<u8>, Vec<u8>), StarlarkError> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    validate_process_args(argv, timeout_secs)?;
    let _ = std::fs::create_dir_all(wd);
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let has_sep = argv[0].contains('/') || argv[0].contains('\\');
        let mut prog = std::path::PathBuf::from(if has_sep {
            argv[0].replace('/', "\\")
        } else {
            argv[0].clone()
        });
        // CreateProcess resolves a relative program path against *this* process's directory, not
        // the child's `current_dir`, but POSIX (and Bazel) resolve it against the working
        // directory: rules_cc runs `./get_env.bat` in the repository directory.
        if has_sep && prog.is_relative() {
            prog = wd.join(prog);
        }
        let mut c = Command::new(&prog);
        if argv[0] == "cmd.exe" {
            for arg in &argv[1..] {
                c.raw_arg(arg);
            }
        } else {
            c.args(&argv[1..]);
        }
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    };
    cmd.current_dir(wd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Bazel always passes `SystemRoot` to repository-rule commands on Windows. Without it
    // `vcvarsall.bat` (run by rules_cc's `get_env.bat`) spins forever in cmd.exe on a clean
    // Visual Studio Build Tools install, and `execute` only returns once the timeout expires.
    #[cfg(windows)]
    if !env.keys().any(|k| k.eq_ignore_ascii_case("SystemRoot")) {
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
    }
    // Like Bazel's `process-wrapper`, run the command in its own session so it has no controlling terminal
    // (tools such as `patch` would otherwise prompt on /dev/tty).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        extern "C" {
            fn setsid() -> i32;
        }
        // SAFETY: `setsid` is async-signal-safe and takes no arguments.
        unsafe {
            cmd.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
    }
    // Unix: `posix_spawn` with `POSIX_SPAWN_SETSID` (no fork of the daemon's address space); the
    // `Command` + `pre_exec` path above remains for what it cannot express.
    #[cfg(unix)]
    let fast =
        match crate::netrc::retry_etxtbsy(|| crate::spawn::spawn_in_new_session(argv, wd, env)) {
            Ok(f) => f,
            Err(e) => return Ok(spawn_failure(argv, &e)),
        };
    #[cfg(not(unix))]
    let fast: Option<()> = None;
    let mut child = None;
    #[cfg(unix)]
    let mut spawned_pid = None;
    let (mut so, mut se): (Box<dyn Read + Send>, Box<dyn Read + Send>) = match fast {
        #[cfg(unix)]
        Some(sp) => {
            spawned_pid = Some(sp.pid);
            (Box::new(sp.stdout), Box::new(sp.stderr))
        }
        #[allow(unreachable_patterns)]
        _ => {
            let mut c = match crate::spawn_retry_etxtbsy(&mut cmd) {
                Ok(c) => c,
                Err(e) => return Ok(spawn_failure(argv, &e)),
            };
            let so = c.stdout.take().unwrap();
            let se = c.stderr.take().unwrap();
            child = Some(c);
            (Box::new(so), Box::new(se))
        }
    };
    let t1 = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = so.read_to_end(&mut b);
        b
    });
    let t2 = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = se.read_to_end(&mut b);
        b
    });
    let try_wait = |child: &mut Option<std::process::Child>| -> std::io::Result<_> {
        #[cfg(unix)]
        if let Some(pid) = spawned_pid {
            return crate::spawn::try_wait(pid);
        }
        child.as_mut().expect("spawned child").try_wait()
    };
    let start = std::time::Instant::now();
    let code = loop {
        match try_wait(&mut child) {
            Ok(Some(st)) => {
                #[cfg(unix)]
                let terminated_by_sigterm = {
                    use std::os::unix::process::ExitStatusExt;
                    st.signal() == Some(15)
                };
                #[cfg(unix)]
                if terminated_by_sigterm {
                    let _ = t1.join();
                    let _ = t2.join();
                    return err("execute command terminated by SIGTERM");
                }
                #[cfg(unix)]
                let exit_code = st.code().unwrap_or_else(|| {
                    use std::os::unix::process::ExitStatusExt;
                    // Java reports a signal death as 128 + signal.
                    st.signal().map(|sg| 128 + sg).unwrap_or(-1)
                });
                #[cfg(not(unix))]
                let exit_code = st.code().unwrap_or(-1);
                break exit_code;
            }
            Ok(None) => {
                if start.elapsed().as_secs() as i64 >= timeout_secs {
                    #[cfg(unix)]
                    if let Some(pid) = spawned_pid {
                        crate::spawn::kill_and_reap(pid);
                    }
                    if let Some(c) = child.as_mut() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    let _ = t1.join();
                    let _ = t2.join();
                    return Ok((256, vec![], b"Timed out".to_vec()));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => return err(format!("Failed to wait for process: {e}")),
        }
    };
    let out = t1.join().unwrap_or_default();
    let errs = t2.join().unwrap_or_default();
    Ok((code, out, errs))
}

/// Applies a patch natively (port of Bazel's `PatchUtil`); no external `patch` binary.
pub fn apply_patch(
    dir: &Path,
    patch_file: &Path,
    strip: i64,
    _env: &BTreeMap<String, String>,
) -> Result<(), String> {
    crate::patch::apply(patch_file, strip, dir).map_err(|e| match e {
        crate::patch::PatchError::Failed(m) => {
            format!("Error applying patch {}: {}", patch_file.display(), m)
        }
        crate::patch::PatchError::Io(m) => m,
    })
}

impl Rt {
    pub fn downloader(&self) -> Downloader {
        let mut d = Downloader::new();
        d.distdirs = self.opts.distdirs.clone();
        d.disable_download = self.opts.disable_download;
        d.timeout = crate::rt::scale_timeout(d.timeout, self.opts.experimental_scale_timeouts);
        if let Some(c) = &self.opts.repository_cache {
            d.repo_cache = Some(RepositoryCache::new(c.clone()));
        }
        d.retries = self.opts.download_retries;
        let tuning = &self.opts.download_tuning;
        d.timeout_scaling = tuning.timeout_scaling();
        d.retry_max_timeout = tuning.http_connector_retry_max_timeout;
        d.cache_hardlinks = tuning.repository_cache_hardlinks;
        d.max_parallel_downloads = tuning.http_max_parallel_downloads;
        d.rewriter = self.opts.downloader_rewriter.clone();
        d.credential_helpers = self.opts.credential_helpers.clone();
        d.client_env = (*self.client_env()).clone();
        d.remote_downloader = crate::remote_downloader::get(&self.opts.output_base);
        d
    }

    pub(crate) fn register_ctx(&self, data: CtxData) -> usize {
        let mut st = self.state.lock().unwrap();
        st.ctxs.push(Some(data));
        let idx = st.ctxs.len() - 1;
        THREAD_CTXS.with(|s| s.borrow_mut().push(idx));
        idx
    }

    pub(crate) fn drop_ctx(&self, idx: usize) {
        if let Some(c) = self.state.lock().unwrap().ctxs.get_mut(idx) {
            *c = None;
        }
        THREAD_CTXS.with(|s| s.borrow_mut().retain(|i| *i != idx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_lookups_share_one_parse_and_stay_correct() {
        let facts = Value::Host("Facts".into(), r#"{"b":{"x":[1,2]},"a":"v"}"#.to_string());
        for _ in 0..3 {
            let got = facts_op("get:Facts", &[facts.clone(), Value::String("a".into())]).unwrap();
            assert!(matches!(got, Value::String(s) if s == "v"));
            let has = facts_op(
                "contains:Facts",
                &[facts.clone(), Value::String("b".into())],
            );
            assert!(matches!(has, Ok(Value::Bool(true))));
            let missing = facts_op(
                "contains:Facts",
                &[facts.clone(), Value::String("z".into())],
            );
            assert!(matches!(missing, Ok(Value::Bool(false))));
        }
        // A different document is not confused with a cached one.
        let other = Value::Host("Facts".into(), r#"{"a":"w"}"#.to_string());
        let got = facts_op("get:Facts", &[other, Value::String("a".into())]).unwrap();
        assert!(matches!(got, Value::String(s) if s == "w"));
    }

    #[test]
    fn normalize_keeps_leading_parent_dirs() {
        assert_eq!(normalize(Path::new("../foo")), PathBuf::from("../foo"));
        assert_eq!(
            normalize(Path::new("../../a/./b")),
            PathBuf::from("../../a/b")
        );
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(normalize(Path::new("a/b/../c")), PathBuf::from("a/c"));
        assert_eq!(normalize(Path::new("/../x")), PathBuf::from("/x"));
    }

    #[test]
    fn file_bytes_round_trip_through_string() {
        let all: Vec<u8> = (0..=255u8).collect();
        for bytes in [
            all,
            b"caf\xc3\xa9 ok".to_vec(),
            b"\xff\xfe\xc3".to_vec(),
            b"a\xe2\x82".to_vec(),
        ] {
            assert_eq!(encode_file_string(&decode_file_bytes(&bytes)), bytes);
        }
        assert_eq!(decode_file_bytes("é".as_bytes()), "é");
    }

    fn test_context(dir: PathBuf) -> CtxData {
        CtxData {
            kind: CtxKind::Repository,
            name: "test+".into(),
            original_name: "test".into(),
            canonical: "test+".into(),
            dir,
            attr: Value::None,
            modules: Value::None,
            root_has_non_dev: false,
            env_seen: Arc::new(Mutex::new(BTreeMap::new())),
            file_inputs: Arc::new(Mutex::new(BTreeMap::new())),
            rec: Arc::new(Mutex::new(Vec::new())),
            label_repo: "test".into(),
            label_pkg: String::new(),
            reproducible: Arc::new(Mutex::new(false)),
            facts: Value::None,
            is_isolated: false,
            extension_id: None,
            remotable: false,
            exec_properties: BTreeMap::new(),
        }
    }

    #[test]
    fn delete_handles_ignored_paths_and_io_errors() {
        let root = std::env::temp_dir().join(format!("zel-ctx-delete-{}", std::process::id()));
        let ws = root.join("ws");
        let repo = root.join("repo");
        std::fs::create_dir_all(ws.join("ignored")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(ws.join(".bazelignore"), "ignored\n").unwrap();
        std::fs::write(ws.join("ignored/file"), "ignored").unwrap();
        std::fs::write(ws.join("keep"), "keep").unwrap();
        std::fs::write(repo.join("file"), "file").unwrap();
        let rt = Rt::new(
            ExternalOptions {
                workspace_root: ws.clone(),
                ..Default::default()
            },
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let idx = rt.register_ctx(test_context(repo.clone()));
        let mut ctx = EvalContext::default();
        let mut delete = |path: &Path| {
            dispatch_object(
                &rt,
                &mut ctx,
                "method:repository_ctx.delete",
                vec![
                    Value::Host("repository_ctx".into(), idx.to_string()),
                    str_value(path.to_string_lossy()),
                ],
                BTreeMap::new(),
            )
        };
        assert_eq!(delete(&ws.join("ignored/file")).unwrap(), Value::Bool(true));
        assert_eq!(
            delete(&ws.join("ignored/file")).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(delete(&ws.join("keep")).unwrap(), Value::Bool(false));
        #[cfg(unix)]
        assert!(delete(&repo.join("file/child")).is_err());
        #[cfg(windows)]
        assert_eq!(
            delete(&repo.join("file/child")).unwrap(),
            Value::Bool(false)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rename_replaces_dangling_symlink() {
        let dir = std::env::temp_dir().join(format!("zel-ctx-rename-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("src"), "content").unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), dir.join("dst")).unwrap();
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let idx = rt.register_ctx(test_context(dir.clone()));
        dispatch_object(
            &rt,
            &mut EvalContext::default(),
            "method:repository_ctx.rename",
            vec![
                Value::Host("repository_ctx".into(), idx.to_string()),
                str_value("src"),
                str_value("dst"),
            ],
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("dst")).unwrap(), "content");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn readdir_is_recorded_only_for_the_context_running_it() {
        let root = std::env::temp_dir().join(format!("zel-ctx-readdir-{}", std::process::id()));
        let (outer_dir, inner_dir, watched) =
            (root.join("outer"), root.join("inner"), root.join("watched"));
        for d in [&outer_dir, &inner_dir, &watched] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(watched.join("f"), "x").unwrap();
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        // The outer repository is waiting on the inner one, which runs on this thread.
        let outer = rt.register_ctx(test_context(outer_dir));
        let inner = rt.register_ctx(test_context(inner_dir));
        dispatch_object(
            &rt,
            &mut EvalContext::default(),
            "method:path.readdir",
            vec![Value::Host("path".into(), watched.display().to_string())],
            BTreeMap::new(),
        )
        .unwrap();
        let recorded = |idx: usize| -> Vec<String> {
            let st = rt.state.lock().unwrap();
            let c = st.ctxs[idx].as_ref().unwrap();
            let rec = c.rec.lock().unwrap();
            rec.iter().map(|(k, _)| k.clone()).collect()
        };
        assert!(
            recorded(inner).iter().any(|k| k.starts_with("DIRENTS:")),
            "the running context records the directory"
        );
        assert!(
            recorded(outer).is_empty(),
            "an overlapping context does not: {:?}",
            recorded(outer)
        );
        rt.drop_ctx(inner);
        rt.drop_ctx(outer);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn execute_rejects_empty_arguments_and_nonpositive_timeout() {
        let env = BTreeMap::new();
        let dir = std::env::temp_dir();
        assert!(run_process(&[], &dir, &env, 1).is_err());
        for timeout in [0, -1] {
            assert!(run_process(&["unused".into()], &dir, &env, timeout).is_err());
        }
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let idx = rt.register_ctx(test_context(dir));
        let mut kw = BTreeMap::new();
        kw.insert("arguments".into(), list_value(vec![str_value("unused")]));
        kw.insert(
            "timeout".into(),
            Value::Int(zel_starlark::BigInt::from_str_auto("-999999999999999999999").unwrap()),
        );
        assert!(dispatch_object(
            &rt,
            &mut EvalContext::default(),
            "method:repository_ctx.execute",
            vec![Value::Host("repository_ctx".into(), idx.to_string())],
            kw,
        )
        .is_err());
    }

    #[test]
    fn pending_downloads_are_drained_by_context() {
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        for owner in [1, 2] {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((Err("download failed".to_string()), vec![]))
                .unwrap();
            register_pending_download(
                &rt,
                PendingDownload {
                    owner,
                    receiver: Some(rx),
                    output: PathBuf::new(),
                    target: PathBuf::new(),
                    allow_fail: false,
                    extract_after: false,
                    tmp_dir: None,
                    extract_opts: None,
                    deferred: None,
                    canonical: "test+".into(),
                    urls: vec![],
                    report_cache_hit: false,
                },
            );
        }
        assert!(finish_pending_downloads(&rt, 1).is_err());
        assert!(rt.state.lock().unwrap().pending_downloads[0].is_none());
        assert!(rt.state.lock().unwrap().pending_downloads[1].is_some());
        assert!(finish_pending_downloads(&rt, 2).is_err());
    }

    #[cfg(unix)]
    fn exec_env() -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_string(), "bar baz".to_string());
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        env
    }

    #[cfg(unix)]
    #[test]
    fn execute_runs_in_its_own_session_with_cwd_env_and_null_stdin() {
        let dir = std::env::temp_dir().join(format!("zel-exec-spawn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = "pwd -P; echo \"$FOO:${HOME-unset}\"; cat | wc -c; ps -o pid= -o pgid= -p $$";
        // `/bin/sh` is spawned directly, bare `sh` is found through the child's PATH.
        for prog in ["/bin/sh", "sh"] {
            let argv = vec![prog.to_string(), "-c".into(), script.into()];
            let (code, out, err) = run_process(&argv, &dir, &exec_env(), 20).unwrap();
            assert_eq!(code, 0, "{prog}: {}", String::from_utf8_lossy(&err));
            let text = String::from_utf8_lossy(&out).into_owned();
            let mut lines = text.lines();
            assert_eq!(
                lines.next().unwrap(),
                dir.canonicalize().unwrap().to_str().unwrap()
            );
            assert_eq!(lines.next().unwrap(), "bar baz:unset");
            assert_eq!(lines.next().unwrap().trim(), "0", "stdin is /dev/null");
            let mut ids = lines.next().unwrap().split_whitespace();
            let (pid, pgid) = (ids.next().unwrap(), ids.next().unwrap());
            assert_eq!(pid, pgid, "{prog}: child must lead its own session");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn execute_restores_default_sigpipe_and_reports_failures_like_before() {
        let dir = std::env::temp_dir();
        let env = exec_env();
        let pipe = vec!["/bin/sh".into(), "-c".into(), "kill -PIPE $$".into()];
        assert_eq!(run_process(&pipe, &dir, &env, 10).unwrap().0, 128 + 13);
        let missing = vec!["/nonexistent/zel-tool".to_string()];
        let (code, _, err) = run_process(&missing, &dir, &env, 10).unwrap();
        assert_eq!(code, 1);
        let err = String::from_utf8_lossy(&err);
        assert!(err.contains("execvp(/nonexistent/zel-tool, ...)"), "{err}");
        assert!(err.contains("No such file or directory"), "{err}");
        let bare = vec!["zel-no-such-tool".to_string()];
        assert_eq!(run_process(&bare, &dir, &env, 10).unwrap().0, 1);
    }

    #[cfg(unix)]
    #[test]
    fn execute_path_search_skips_unusable_entries_and_resolves_relative_entries() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("zel-exec-path-{}", std::process::id()));
        let (bad, good, rel) = (root.join("bad"), root.join("good"), root.join("rel"));
        for d in [&bad, &good, &rel] {
            std::fs::create_dir_all(d).unwrap();
        }
        let script = |dir: &Path, mode: u32, body: &str| {
            let f = dir.join("zel-tool");
            std::fs::write(&f, body).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // An earlier entry that is not executable must not hide a later one (`execvp` -> EACCES, next).
        script(&bad, 0o644, "#!/bin/sh\necho bad\n");
        script(&good, 0o755, "#!/bin/sh\necho good\n");
        let mut env = exec_env();
        env.insert(
            "PATH".into(),
            format!("{}:{}", bad.display(), good.display()),
        );
        let argv = vec!["zel-tool".to_string()];
        let (code, out, err) = run_process(&argv, &root, &env, 20).unwrap();
        assert_eq!(
            (code, out.as_slice()),
            (0, b"good\n".as_slice()),
            "{}",
            String::from_utf8_lossy(&err)
        );
        // A relative PATH entry is relative to the (here also relative) working directory.
        script(&rel, 0o755, "#!/bin/sh\necho rel\n");
        env.insert("PATH".into(), "rel".into());
        let cwd = std::env::current_dir().unwrap();
        let relative_root = root.strip_prefix("/").unwrap();
        let up = std::path::Path::new("..");
        let mut to_root = std::path::PathBuf::new();
        for _ in cwd.components().skip(1) {
            to_root.push(up);
        }
        let relative_wd = to_root.join(relative_root);
        let (code, out, err) = run_process(&argv, &relative_wd, &env, 20).unwrap();
        assert_eq!(
            (code, out.as_slice()),
            (0, b"rel\n".as_slice()),
            "{}",
            String::from_utf8_lossy(&err)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn execute_clears_a_blocked_signal_mask_like_command_does() {
        // SAFETY: blocks and restores SIGUSR1 on this thread only.
        let old = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            old
        };
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "kill -USR1 $$; echo alive".into(),
        ];
        let code = run_process(&argv, &std::env::temp_dir(), &exec_env(), 10).map(|r| r.0);
        // SAFETY: restores the saved mask.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
        assert_eq!(
            code.unwrap(),
            128 + libc::SIGUSR1,
            "child must receive SIGUSR1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn execute_runs_scripts_without_a_shebang_and_times_out() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("zel-exec-noshebang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("tool");
        std::fs::write(&script, "echo ran-via-sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // `execvp` (and so `Command`) falls back to `sh` for ENOEXEC; so must the new path.
        let argv = vec!["./tool".to_string()];
        let (code, out, err) = run_process(&argv, &dir, &exec_env(), 20).unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(out, b"ran-via-sh\n");
        // A relative path with a directory part resolves against the working directory.
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/tool2"), "#!/bin/sh\necho \"$0\"\n").unwrap();
        std::fs::set_permissions(
            dir.join("bin/tool2"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let argv = vec!["bin/tool2".to_string()];
        let (code, out, _) = run_process(&argv, &dir, &exec_env(), 20).unwrap();
        // The script sees the path as written, like `execvp`/`Command`, not an absolute one.
        assert_eq!((code, out.as_slice()), (0, b"bin/tool2\n".as_slice()));
        let sleep = vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()];
        let started = std::time::Instant::now();
        let (code, _, err) = run_process(&sleep, &dir, &exec_env(), 1).unwrap();
        assert_eq!((code, err.as_slice()), (256, b"Timed out".as_slice()));
        assert!(started.elapsed().as_secs() < 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn execute_aborts_on_sigterm_but_not_exit_143() {
        let dir = std::env::temp_dir();
        let env = BTreeMap::new();
        let signal = vec!["/bin/sh".into(), "-c".into(), "kill -TERM $$".into()];
        assert!(run_process(&signal, &dir, &env, 10)
            .unwrap_err()
            .0
            .contains("SIGTERM"));
        let exit = vec!["/bin/sh".into(), "-c".into(), "exit 143".into()];
        assert_eq!(run_process(&exit, &dir, &env, 10).unwrap().0, 143);
    }

    #[test]
    fn attribute_collections_are_frozen_and_not_structs() {
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let defs = vec![(
            "items".to_string(),
            AttrDef {
                kind: crate::model::AttrKind::StringList,
                default: None,
                mandatory: false,
                values: vec![],
                allow_empty: true,
            },
        )];
        let attrs = build_attr_struct(&rt, &defs, &[], "", "", ("", "")).unwrap();
        let Value::Struct(attrs) = attrs else {
            panic!("expected attributes");
        };
        assert!(attrs.fields["items"].is_immutable());
        assert!(attrs.add(&StructValue::new(BTreeMap::new())).is_err());
        assert!(StructValue::new(BTreeMap::new()).add(&attrs).is_err());
    }

    #[test]
    fn path_fields_are_not_callable() {
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let mut ctx = EvalContext::default();
        let path = path_value(&std::env::temp_dir());
        for field in ["exists", "basename", "dirname", "is_dir", "realpath"] {
            assert!(dispatch_object(
                &rt,
                &mut ctx,
                &format!("attr:path.{field}"),
                vec![path.clone()],
                BTreeMap::new(),
            )
            .is_ok());
            let err = dispatch_object(
                &rt,
                &mut ctx,
                &format!("method:path.{field}"),
                vec![path.clone()],
                BTreeMap::new(),
            )
            .unwrap_err();
            assert!(err.0.contains("object is not callable"), "{}", err.0);
        }
    }

    #[test]
    fn cache_hit_reports_are_deduplicated_by_hash_and_url() {
        CTX_CACHE_HITS.with(|hits| hits.borrow_mut().clear());
        record_cache_hit("abc".into(), "https://example.test/a".into());
        record_cache_hit("abc".into(), "https://example.test/a".into());
        record_cache_hit("abc".into(), "https://example.test/b".into());
        let hits = CTX_CACHE_HITS.with(|hits| hits.borrow().clone());
        assert_eq!(
            hits,
            vec![
                ("abc".into(), "https://example.test/a".into()),
                ("abc".into(), "https://example.test/b".into())
            ]
        );
    }

    #[test]
    fn test_repo_metadata_rules() {
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let dir = std::env::temp_dir().join("test_repo_metadata");
        let _ = std::fs::create_dir_all(&dir);
        let data = CtxData {
            kind: CtxKind::Repository,
            name: "test_repo+".into(),
            original_name: "test_repo".into(),
            canonical: "test_repo+".into(),
            dir,
            attr: Value::None,
            modules: Value::None,
            root_has_non_dev: false,
            env_seen: Arc::new(Mutex::new(BTreeMap::new())),
            file_inputs: Arc::new(Mutex::new(BTreeMap::new())),
            rec: Arc::new(Mutex::new(Vec::new())),
            label_repo: "test_repo".into(),
            label_pkg: String::new(),
            reproducible: Arc::new(Mutex::new(false)),
            facts: Value::None,
            is_isolated: false,
            extension_id: None,
            remotable: false,
            exec_properties: BTreeMap::new(),
        };
        let idx = rt.register_ctx(data);

        // reproducible = True with non-empty attrs must error
        let mut kw = BTreeMap::new();
        kw.insert("reproducible".into(), Value::Bool(true));
        kw.insert(
            "attrs_for_reproducibility".into(),
            dict_value(vec![(str_value("sha256"), str_value("abc"))]),
        );

        let mut eval_ctx = EvalContext::default();
        let pos = vec![Value::Host("repository_ctx".into(), idx.to_string())];
        let r = dispatch_object(
            &rt,
            &mut eval_ctx,
            "method:repository_ctx.repo_metadata",
            pos,
            kw,
        );
        assert!(r.is_err());
        assert!(r
            .unwrap_err()
            .0
            .contains("attrs_for_reproducibility can only be specified if reproducible is False"));
        let metadata = dispatch_object(
            &rt,
            &mut eval_ctx,
            "method:repository_ctx.repo_metadata",
            vec![Value::Host("repository_ctx".into(), idx.to_string())],
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(metadata.type_name(), "repo_metadata");
        assert!(!metadata.is_hashable());
        assert_eq!(metadata.repr(), "<repo_metadata>");
        assert_eq!(metadata.to_string(), "<repo_metadata>");
        assert!(dispatch_object(
            &rt,
            &mut eval_ctx,
            "attr:repo_metadata.reproducible",
            vec![metadata],
            BTreeMap::new(),
        )
        .is_err());
    }

    #[test]
    fn test_ctx_copy() {
        let rt = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let dir = std::env::temp_dir().join(format!("test_ctx_copy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let data = CtxData {
            kind: CtxKind::Repository,
            name: "test_copy+".into(),
            original_name: "test_copy".into(),
            canonical: "test_copy+".into(),
            dir: dir.clone(),
            attr: Value::None,
            modules: Value::None,
            root_has_non_dev: false,
            env_seen: Arc::new(Mutex::new(BTreeMap::new())),
            file_inputs: Arc::new(Mutex::new(BTreeMap::new())),
            rec: Arc::new(Mutex::new(Vec::new())),
            label_repo: "test_copy".into(),
            label_pkg: String::new(),
            reproducible: Arc::new(Mutex::new(false)),
            facts: Value::None,
            is_isolated: false,
            extension_id: None,
            remotable: false,
            exec_properties: BTreeMap::new(),
        };
        let idx = rt.register_ctx(data);

        let src = dir.join("src.txt");
        std::fs::write(&src, b"copied content").unwrap();

        // `copy(src, dst)` takes its paths positionally (they are not named parameters).
        let kw = BTreeMap::new();

        let mut eval_ctx = EvalContext::default();
        let pos = vec![
            Value::Host("repository_ctx".into(), idx.to_string()),
            Value::String(src.to_string_lossy().to_string()),
            Value::String(dir.join("dst.txt").to_string_lossy().to_string()),
        ];
        let err =
            dispatch_object(&rt, &mut eval_ctx, "method:repository_ctx.copy", pos, kw).unwrap_err();
        assert!(
            err.0
                .contains("'repository_ctx' value has no field or method 'copy'"),
            "{}",
            err.0
        );
    }

    #[test]
    fn test_ctx_tag_sort_key() {
        let rt = Rt::new(
            ExternalOptions {
                isolated_extension_usages: true,
                ..Default::default()
            },
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let dir = std::env::temp_dir().join("test_ctx_tag_sort");
        let data = CtxData {
            kind: CtxKind::Module,
            name: "ext".into(),
            original_name: "ext".into(),
            canonical: "ext+".into(),
            dir,
            attr: Value::None,
            modules: Value::None,
            root_has_non_dev: false,
            env_seen: Arc::new(Mutex::new(BTreeMap::new())),
            file_inputs: Arc::new(Mutex::new(BTreeMap::new())),
            rec: Arc::new(Mutex::new(Vec::new())),
            label_repo: "ext".into(),
            label_pkg: String::new(),
            reproducible: Arc::new(Mutex::new(false)),
            facts: dict_value(vec![(
                str_value("persisted_key"),
                str_value("persisted_val"),
            )]),
            is_isolated: true,
            extension_id: Some("@@//:e.bzl%ext".into()),
            remotable: false,
            exec_properties: BTreeMap::new(),
        };
        let disabled = Rt::new(
            ExternalOptions::default(),
            Arc::new(crate::resolve::Resolution::empty()),
        );
        let disabled_idx = disabled.register_ctx(data.clone());
        assert!(dispatch_object(
            &disabled,
            &mut EvalContext::default(),
            "attr:module_ctx.is_isolated",
            vec![Value::Host("module_ctx".into(), disabled_idx.to_string())],
            BTreeMap::new(),
        )
        .is_err());
        let idx = rt.register_ctx(data);

        // Verify module_ctx.facts and is_isolated
        let mut eval_ctx = EvalContext::default();
        let pos = vec![Value::Host("module_ctx".into(), idx.to_string())];
        let facts_val = dispatch_object(
            &rt,
            &mut eval_ctx,
            "attr:module_ctx.facts",
            pos.clone(),
            BTreeMap::new(),
        )
        .unwrap();
        match facts_val {
            Value::Dict(d) => assert!(d
                .lock()
                .unwrap()
                .entries
                .iter()
                .any(|(k, _)| matches!(k, Value::String(s) if s == "persisted_key"))),
            _ => panic!("Expected facts dict"),
        }
        let iso_val = dispatch_object(
            &rt,
            &mut eval_ctx,
            "attr:module_ctx.is_isolated",
            pos.clone(),
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(iso_val, Value::Bool(true));

        // Test tag_sort_key
        let mut f1 = BTreeMap::new();
        f1.insert(
            "_sort_key".into(),
            Value::Tuple(vec![int_value(0), int_value(1)]),
        );
        let tag1 = Value::Struct(Arc::new(zel_starlark::StructValue::new(f1)));

        let mut f2 = BTreeMap::new();
        f2.insert(
            "_sort_key".into(),
            Value::Tuple(vec![int_value(1), int_value(0)]),
        );
        let tag2 = Value::Struct(Arc::new(zel_starlark::StructValue::new(f2)));

        // `tag` is positional-only.
        let mut pos1 = pos.clone();
        pos1.push(tag1);
        let k1 = dispatch_object(
            &rt,
            &mut eval_ctx,
            "method:module_ctx.tag_sort_key",
            pos1,
            BTreeMap::new(),
        )
        .unwrap();

        let mut pos2 = pos;
        pos2.push(tag2);
        let k2 = dispatch_object(
            &rt,
            &mut eval_ctx,
            "method:module_ctx.tag_sort_key",
            pos2,
            BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(k1, Value::Tuple(vec![int_value(0), int_value(1)]));
        assert_eq!(k2, Value::Tuple(vec![int_value(1), int_value(0)]));
    }

    #[test]
    fn find_program_on_path_windows_resolves_exe_and_pathext_and_skips_relative() {
        let root = std::env::temp_dir().join(format!("zel_which_win_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let rel_dir = root.join("rel");
        let dir_a = root.join("dir_a");
        let dir_b = root.join("dir_b");
        std::fs::create_dir_all(&rel_dir).unwrap();
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let git_exe = dir_a.join("git.exe");
        let wrapper_cmd = dir_b.join("wrapper.cmd");
        let custom_ps1 = dir_b.join("custom.ps1");
        std::fs::write(rel_dir.join("git.exe"), b"rel").unwrap();
        std::fs::write(&git_exe, b"exe").unwrap();
        std::fs::write(&wrapper_cmd, b"@echo off\r\n").unwrap();
        std::fs::write(&custom_ps1, b"Write-Host ok\n").unwrap();

        let mut env = BTreeMap::new();
        env.insert(
            "Path".into(),
            format!("relative_bin;{};{}", dir_a.display(), dir_b.display()),
        );

        assert_eq!(
            find_program_on_path("git", &env, true),
            Some(git_exe.clone())
        );
        assert_eq!(find_program_on_path("git.exe", &env, true), Some(git_exe));
        assert_eq!(
            find_program_on_path("wrapper", &env, true),
            Some(wrapper_cmd)
        );
        assert_eq!(find_program_on_path("custom", &env, true), None);

        env.insert("Pathext".into(), ".EXE;.PS1".into());
        assert_eq!(find_program_on_path("custom", &env, true), Some(custom_ps1));
        assert_eq!(find_program_on_path("wrapper", &env, true), None);

        // Unix mode splits on `:`, requires `"PATH"`, and does not append `.exe` / `PATHEXT`.
        let mut unix_env = BTreeMap::new();
        unix_env.insert(
            "PATH".into(),
            format!("{}:{}", dir_a.display(), dir_b.display()),
        );
        assert_eq!(find_program_on_path("git", &unix_env, false), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn int_and_int_list_attrs_enforce_signed_32_bit_range() {
        let defs = vec![
            (
                "count".to_string(),
                AttrDef {
                    kind: crate::model::AttrKind::Int,
                    default: Some(AttrVal::Int(0)),
                    mandatory: false,
                    values: vec![],
                    allow_empty: true,
                },
            ),
            (
                "counts".to_string(),
                AttrDef {
                    kind: crate::model::AttrKind::IntList,
                    default: Some(AttrVal::List(vec![])),
                    mandatory: false,
                    values: vec![],
                    allow_empty: true,
                },
            ),
        ];

        // Exact i32 bounds succeed.
        let mut ok_kw = BTreeMap::new();
        ok_kw.insert("name".into(), str_value("ok_repo"));
        ok_kw.insert(
            "count".into(),
            Value::Int(zel_starlark::BigInt::from_i64(i64::from(i32::MIN))),
        );
        ok_kw.insert(
            "counts".into(),
            list_value(vec![
                Value::Int(zel_starlark::BigInt::from_i64(i64::from(i32::MIN))),
                Value::Int(zel_starlark::BigInt::from_i64(i64::from(i32::MAX))),
            ]),
        );
        validate_repo_rule_call("my_rule", &defs, &ok_kw, &[]).unwrap();
        let mut ok_tag = ok_kw.clone();
        ok_tag.remove("name");
        validate_tag_call("my_tag", &defs, &ok_tag, &[]).unwrap();

        // i32::MAX + 1 on `attr.int` is rejected.
        let mut over_i64 = BTreeMap::new();
        over_i64.insert("name".into(), str_value("r"));
        over_i64.insert(
            "count".into(),
            Value::Int(zel_starlark::BigInt::from_i64(i64::from(i32::MAX) + 1)),
        );
        let e1 = validate_repo_rule_call("my_rule", &defs, &over_i64, &[]).unwrap_err();
        assert_eq!(
            e1.0,
            "in call to 'my_rule' repo rule with name 'r', for attribute 'count', got 2147483648, want value in signed 32-bit range"
        );

        // BigInt beyond i64 on `attr.int` and `attr.int_list` is rejected on both repo rules and tags.
        let huge =
            Value::Int(zel_starlark::BigInt::from_str_radix("100000000000000000000", 10).unwrap());
        let mut over_tag = BTreeMap::new();
        over_tag.insert("count".into(), huge.clone());
        let e2 = validate_tag_call("my_tag", &defs, &over_tag, &[]).unwrap_err();
        assert_eq!(
            e2.0,
            "in 'my_tag' tag, for attribute 'count', got 100000000000000000000, want value in signed 32-bit range"
        );

        let mut over_list = BTreeMap::new();
        over_list.insert("counts".into(), list_value(vec![int_value(1), huge]));
        let e3 = validate_tag_call("my_tag", &defs, &over_list, &[]).unwrap_err();
        assert_eq!(
            e3.0,
            "in 'my_tag' tag, for element 1 of attribute 'counts', got 100000000000000000000, want value in signed 32-bit range"
        );
    }
}
