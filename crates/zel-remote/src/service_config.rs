// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `--remote_grpc_service_config` (`RemoteGrpcServiceConfig`): the subset of the gRPC service
//! config JSON that Bazel accepts, namely top-level `methodConfig` entries with `name` objects
//! (`service` and optional `method`) and a `timeout`. Everything else is rejected.

use std::time::Duration;
use zel_proto::json::{self, Json};

const TOP_LEVEL_FIELDS: &[&str] = &["methodConfig"];
const METHOD_CONFIG_FIELDS: &[&str] = &["name", "timeout"];
const NAME_FIELDS: &[&str] = &["service", "method"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct MethodConfig {
    /// `(service, method)`; an empty service matches every call, an empty method the whole
    /// service.
    names: Vec<(String, String)>,
    timeout: Option<Duration>,
}

/// Per-method call settings, matched like grpc-java's `ManagedChannelImpl` does: an exact
/// `service/method` entry wins over a service-wide one, which wins over the catch-all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceConfig {
    methods: Vec<MethodConfig>,
}

impl ServiceConfig {
    /// Loads and validates a service config file.
    pub fn load(path: &str) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        Self::parse(&bytes).map_err(|e| format!("failed to parse {path}: {e}"))
    }

    pub fn parse(text: &[u8]) -> Result<Self, String> {
        let root = json::parse(text)?;
        let Json::Obj(fields) = &root else {
            return Err("service config must be an object".into());
        };
        reject_unsupported(fields, TOP_LEVEL_FIELDS, "service config")?;
        let mut methods = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let Some(list) = root.get("methodConfig") else {
            return Ok(Self { methods });
        };
        let Json::Arr(list) = list else {
            return Err("methodConfig must be an array".into());
        };
        for (i, entry) in list.iter().enumerate() {
            let path = format!("methodConfig[{i}]");
            let Json::Obj(fields) = entry else {
                return Err(format!("{path} must be an object"));
            };
            reject_unsupported(fields, METHOD_CONFIG_FIELDS, &path)?;
            let mut names = Vec::new();
            match entry.get("name") {
                Some(Json::Arr(list)) => {
                    for (j, n) in list.iter().enumerate() {
                        let npath = format!("{path}.name[{j}]");
                        let Json::Obj(nf) = n else {
                            return Err(format!("{npath} must be an object"));
                        };
                        reject_unsupported(nf, NAME_FIELDS, &npath)?;
                        let text = |k: &str| match n.get(k) {
                            None => Ok(String::new()),
                            Some(Json::Str(s)) => Ok(s.clone()),
                            Some(_) => Err(format!("{npath}.{k} must be a string")),
                        };
                        let (service, method) = (text("service")?, text("method")?);
                        if service.is_empty() && !method.is_empty() {
                            return Err(format!("{npath} sets a method without a service"));
                        }
                        // gRPC rejects a name that appears in more than one method config.
                        if !seen.insert((service.clone(), method.clone())) {
                            return Err(format!(
                                "{npath} duplicates method name '{service}/{method}'"
                            ));
                        }
                        names.push((service, method));
                    }
                }
                Some(_) => return Err(format!("{path}.name must be an array")),
                None => {}
            }
            let timeout = match entry.get("timeout") {
                None => None,
                Some(Json::Str(s)) => {
                    Some(parse_timeout(s).map_err(|e| format!("{path}.timeout {e}"))?)
                }
                Some(_) => return Err(format!("{path}.timeout must be a string")),
            };
            methods.push(MethodConfig { names, timeout });
        }
        Ok(Self { methods })
    }

    /// The configured timeout for `path` (`/package.Service/Method`), if any.
    pub fn timeout_for(&self, path: &str) -> Option<Duration> {
        let (service, method) = path
            .trim_start_matches('/')
            .split_once('/')
            .unwrap_or((path, ""));
        let mut best: Option<(u8, Option<Duration>)> = None;
        for mc in &self.methods {
            for (s, m) in &mc.names {
                let rank = if s.is_empty() {
                    1
                } else if s == service && m.is_empty() {
                    2
                } else if s == service && m == method {
                    3
                } else {
                    continue;
                };
                if best.is_none_or(|(r, _)| rank > r) {
                    best = Some((rank, mc.timeout));
                }
            }
        }
        best.and_then(|(_, t)| t)
    }
}

fn reject_unsupported(
    fields: &[(String, Json)],
    supported: &[&str],
    path: &str,
) -> Result<(), String> {
    for (k, _) in fields {
        if !supported.contains(&k.as_str()) {
            return Err(format!("{path} contains unsupported field '{k}'"));
        }
    }
    Ok(())
}

/// Parses a proto3 JSON `Duration` (`"1.5s"`: seconds, up to nine fractional digits).
fn parse_timeout(s: &str) -> Result<Duration, String> {
    let bad = || format!("'{s}' is not a duration like \"10s\"");
    let body = s.strip_suffix('s').ok_or_else(bad)?;
    let (secs, frac) = body.split_once('.').unwrap_or((body, ""));
    if secs.is_empty()
        || !secs.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > 9
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let secs: u64 = secs.parse().map_err(|_| bad())?;
    let nanos: u32 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<9}").parse().map_err(|_| bad())?
    };
    Ok(Duration::new(secs, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTION_CACHE: &str = "/build.bazel.remote.execution.v2.ActionCache/GetActionResult";

    #[test]
    fn parses_names_and_timeouts_with_most_specific_match_winning() {
        let c = ServiceConfig::parse(
            br#"{"methodConfig":[
                {"name":[{}],"timeout":"30s"},
                {"name":[{"service":"build.bazel.remote.execution.v2.ActionCache"}],"timeout":"5.5s"},
                {"name":[{"service":"build.bazel.remote.execution.v2.ActionCache","method":"UpdateActionResult"}],"timeout":"1s"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            c.timeout_for(ACTION_CACHE),
            Some(Duration::from_millis(5500))
        );
        assert_eq!(
            c.timeout_for("/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult"),
            Some(Duration::from_secs(1))
        );
        assert_eq!(c.timeout_for("/other.Svc/M"), Some(Duration::from_secs(30)));
        assert_eq!(
            ServiceConfig::parse(b"{}").unwrap().timeout_for("/a.B/c"),
            None
        );
    }

    #[test]
    fn rejects_unsupported_fields_and_malformed_values_like_bazel() {
        let err = |s: &str| ServiceConfig::parse(s.as_bytes()).unwrap_err();
        assert_eq!(
            err(r#"{"loadBalancingConfig":[]}"#),
            "service config contains unsupported field 'loadBalancingConfig'"
        );
        assert_eq!(
            err(r#"{"methodConfig":[{"name":[],"retryPolicy":{}}]}"#),
            "methodConfig[0] contains unsupported field 'retryPolicy'"
        );
        assert_eq!(
            err(r#"{"methodConfig":[{"name":[{"service":"a.B","foo":1}]}]}"#),
            "methodConfig[0].name[0] contains unsupported field 'foo'"
        );
        assert_eq!(err("[]"), "service config must be an object");
        assert!(err(r#"{"methodConfig":[{"timeout":"10"}]}"#).contains("not a duration"));
        assert!(err(r#"{"methodConfig":[{"timeout":"1.1234567891s"}]}"#).contains("not a duration"));
        assert!(
            err(r#"{"methodConfig":[{"name":[{"method":"M"}]}]}"#).contains("without a service")
        );
        assert!(!err("{").is_empty());
        assert_eq!(
            err(r#"{"methodConfig":[{"name":[{"service":"a.B"}]},{"name":[{"service":"a.B"}]}]}"#),
            "methodConfig[1].name[0] duplicates method name 'a.B/'"
        );
        assert!(err(r#"{"methodConfig":[{"name":[{}]},{"name":[{}]}]}"#).contains("duplicates"));
    }

    #[test]
    fn load_reports_missing_and_malformed_files() {
        let dir = std::env::temp_dir().join(format!("zel-svc-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("c.json");
        assert!(ServiceConfig::load(p.to_str().unwrap()).is_err());
        std::fs::write(&p, br#"{"methodConfig":[{"timeout":"2s","name":[{}]}]}"#).unwrap();
        let c = ServiceConfig::load(p.to_str().unwrap()).unwrap();
        assert_eq!(c.timeout_for("/x.Y/z"), Some(Duration::from_secs(2)));
        std::fs::write(&p, b"nope").unwrap();
        let e = ServiceConfig::load(p.to_str().unwrap()).unwrap_err();
        assert!(e.starts_with("failed to parse "), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
