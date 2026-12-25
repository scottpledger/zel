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

//! Platform mapping file parsing and application.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use zel_analysis::{BuildConfigurationKey, NativeSetting};
use zel_options::ParsedCommandOptions;
use zel_packages::PackageLoader;
use zel_starlark::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedStarlarkFlag {
    pub ty: zel_analysis::build_setting_type::BuildSettingType,
    pub value: String,
    pub list_values: Option<Vec<String>>,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappingFlags {
    pub native: BTreeMap<String, NativeSetting>,
    pub starlark: BTreeMap<String, MappedStarlarkFlag>,
}

/// Per-mapping memo of `PlatformMapping::map` results (`PlatformMappingValue`'s
/// `mappingCache`). It is not part of the mapping's identity: clones start empty and all memos
/// compare equal.
#[derive(Default)]
struct MapMemo {
    entries: Mutex<HashMap<BuildConfigurationKey, BuildConfigurationKey>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

/// The memo is invisible in `Debug` output: `AnalysisConfig::fingerprint` hashes it, and the
/// fingerprint must not change as results are memoized.
impl std::fmt::Debug for MapMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MapMemo")
    }
}

impl Clone for MapMemo {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for MapMemo {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for MapMemo {}

/// Upper bound on memoized configurations, so a long-lived mapping cannot grow without limit.
const MAP_MEMO_LIMIT: usize = 4096;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformMapping {
    platforms: BTreeMap<String, MappingFlags>,
    flags: Vec<(MappingFlags, String)>,
    memo: MapMemo,
}

impl PlatformMapping {
    pub fn parse(
        contents: &str,
        parse_label: &dyn Fn(&str) -> Result<String, String>,
        parse_flags: &dyn Fn(&[String]) -> Result<MappingFlags, String>,
    ) -> Result<Self, String> {
        let lines: Vec<&str> = contents
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
            .collect();
        let mut result = Self::default();
        let mut i = 0;
        if lines.is_empty() {
            return Ok(result);
        }
        if !lines[0].eq_ignore_ascii_case("platforms:") && !lines[0].eq_ignore_ascii_case("flags:")
        {
            return Err(format!(
                "Expected 'platforms:' or 'flags:' but got {}",
                lines[0]
            ));
        }
        if lines[i].eq_ignore_ascii_case("platforms:") {
            i += 1;
            while i < lines.len() && !lines[i].eq_ignore_ascii_case("flags:") {
                let label = parse_label(lines[i])?;
                i += 1;
                let start = i;
                while i < lines.len() && lines[i].starts_with("--") {
                    i += 1;
                }
                if i == start {
                    return Err("Expected a flag after platform label".to_string());
                }
                let raw: Vec<String> = lines[start..i]
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect();
                if result.platforms.insert(label, parse_flags(&raw)?).is_some() {
                    return Err(
                        "Got duplicate platform entries but each platform key must be unique"
                            .to_string(),
                    );
                }
            }
        }
        if i < lines.len() {
            if !lines[i].eq_ignore_ascii_case("flags:") {
                return Err(format!("Expected 'flags:' but got {}", lines[i]));
            }
            i += 1;
            while i < lines.len() && lines[i].starts_with("--") {
                let start = i;
                while i < lines.len() && lines[i].starts_with("--") {
                    i += 1;
                }
                if i == lines.len() {
                    return Err("Expected platform label but got end of file".to_string());
                }
                let raw: Vec<String> = lines[start..i]
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect();
                let flags = parse_flags(&raw)?;
                let label = parse_label(lines[i])?;
                i += 1;
                if result.flags.iter().any(|(existing, _)| *existing == flags) {
                    return Err(
                        "Got duplicate flags entries but each flags key must be unique".to_string(),
                    );
                }
                result.flags.push((flags, label));
            }
        }
        if i < lines.len() {
            return Err(format!("Expected end of file but got {}", lines[i]));
        }
        Ok(result)
    }

    /// `(hits, misses)` of the per-configuration memo of [`PlatformMapping::map`].
    pub fn memo_stats(&self) -> (u64, u64) {
        (
            self.memo.hits.load(Ordering::Relaxed),
            self.memo.misses.load(Ordering::Relaxed),
        )
    }

    pub fn map(&self, cfg: &BuildConfigurationKey) -> Result<BuildConfigurationKey, String> {
        if cfg.core_only {
            return Ok(cfg.clone());
        }
        if let Some(hit) = self.memo.entries.lock().unwrap().get(cfg) {
            self.memo.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit.clone());
        }
        self.memo.misses.fetch_add(1, Ordering::Relaxed);
        let out = self.map_uncached(cfg)?;
        let mut entries = self.memo.entries.lock().unwrap();
        if entries.len() >= MAP_MEMO_LIMIT {
            entries.clear();
        }
        entries.insert(cfg.clone(), out.clone());
        Ok(out)
    }

    fn map_uncached(&self, cfg: &BuildConfigurationKey) -> Result<BuildConfigurationKey, String> {
        let mut out = cfg.clone();
        if let Some(platform) = cfg.platforms.first() {
            if let Some(flags) = self.platforms.get(platform) {
                flags.apply(&mut out)?;
            }
        } else {
            for (flags, platform) in &self.flags {
                if flags.matches(cfg) {
                    out.platforms = vec![platform.clone()].into();
                    break;
                }
            }
        }
        Ok(out)
    }
}

impl MappingFlags {
    pub fn parse(
        raw: &[String],
        loader: &Arc<PackageLoader>,
        relative_dir: &zel_vfs::PathFragment,
        canonical: &dyn Fn(&str) -> Result<String, String>,
    ) -> Result<Self, String> {
        let parsed =
            ParsedCommandOptions::parse_for_command("build", raw).map_err(|e| e.to_string())?;
        if !parsed.targets.is_empty() || !parsed.passthrough_args.is_empty() {
            return Err("Unexpected non-option argument in platform mapping".to_string());
        }
        let mut flags = Self::default();
        for (name, description) in &parsed.parsed_options {
            let Some((_, option)) = zel_analysis::build_options::find_option(name) else {
                return Err(format!("Option --{name} is not a configuration option"));
            };
            let value = zel_analysis::build_options::convert_raws(
                option,
                &description.raw_values,
                canonical,
                zel_analysis::build_options::auto_host_cpu(),
            )?;
            let raw = zel_analysis::build_options::encode_unsplit_list(&description.raw_values);
            flags
                .native
                .insert(name.clone(), NativeSetting { raw, value });
        }
        let all = crate::starlark_options::parse_and_validate_starlark_options(
            &parsed,
            loader,
            relative_dir,
            true,
        )?;
        let nondefaults = crate::starlark_options::parse_and_validate_starlark_options(
            &parsed,
            loader,
            relative_dir,
            false,
        )?;
        for (label, (ty, value, list_values)) in all.values {
            flags.starlark.insert(
                label.clone(),
                MappedStarlarkFlag {
                    ty,
                    value,
                    list_values,
                    is_default: !nondefaults.values.contains_key(&label),
                },
            );
        }
        Ok(flags)
    }

    fn matches(&self, cfg: &BuildConfigurationKey) -> bool {
        let options = cfg.build_options_arc();
        self.native.iter().all(|(name, expected)| {
            options
                .get(name)
                .is_some_and(|actual| *actual == expected.value)
        }) && self
            .starlark
            .iter()
            .all(|(label, expected)| match cfg.flag_values.get(label) {
                Some(actual) => match &expected.list_values {
                    Some(items) => cfg.flag_list_values.get(label) == Some(items),
                    None => actual == &expected.value,
                },
                None => expected.is_default,
            })
    }

    pub(crate) fn apply(&self, cfg: &mut BuildConfigurationKey) -> Result<(), String> {
        let mut saved_changes = cfg.transition_changes.clone();
        let saved_baseline = cfg.transition_baseline.clone();
        let saved_post_exec = cfg.post_exec.clone();
        for (name, setting) in &self.native {
            let Some((fragment, option)) = zel_analysis::build_options::find_option(name) else {
                return Err(format!("Unknown configuration option --{name}"));
            };
            if !cfg.build_options_arc().fragments.contains_key(fragment) {
                continue;
            }
            let value = if zel_analysis::build_options::is_list_option(option) {
                let items = zel_analysis::build_options::decode_unsplit_list(&setting.raw);
                zel_analysis::starlark_rule::mk_list(items.into_iter().map(Value::String).collect())
            } else if option.java_type == "boolean" {
                Value::Bool(setting.value.display() == "true")
            } else {
                Value::String(setting.raw.clone())
            };
            zel_analysis::transition::set_setting(
                cfg,
                &format!("//command_line_option:{name}"),
                &value,
            )?;
            if name == "platforms" {
                if let zel_analysis::build_options::ConfigValue::List(platforms) = &setting.value {
                    cfg.platforms = platforms.clone().into();
                }
            }
            let key = format!("//command_line_option:{name}");
            if let Some(changed) = saved_changes.get_mut(&key) {
                *changed = setting.value.display();
            }
            let raw = cfg
                .options
                .get(name)
                .cloned()
                .unwrap_or_else(|| setting.raw.clone());
            cfg.native.insert(
                name.clone(),
                NativeSetting {
                    raw,
                    value: setting.value.clone(),
                },
            );
        }
        for (label, flag) in &self.starlark {
            if flag.is_default {
                cfg.flag_values.remove(label);
                cfg.flag_list_values.remove(label);
                cfg.flag_types.remove(label);
            } else {
                cfg.flag_values.insert(label.clone(), flag.value.clone());
                if let Some(items) = &flag.list_values {
                    cfg.flag_list_values.insert(label.clone(), items.clone());
                } else {
                    cfg.flag_list_values.remove(label);
                }
                cfg.flag_types.insert(label.clone(), flag.ty);
            }
            if let Some(changed) = saved_changes.get_mut(label) {
                *changed = zel_analysis::starlark_rule::render_flag_value(flag.ty, &flag.value);
            }
        }
        cfg.transition_changes = saved_changes;
        cfg.transition_baseline = saved_baseline;
        cfg.post_exec = saved_post_exec;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_analysis::build_options::ConfigValue;

    fn parse_flags(raw: &[String]) -> Result<MappingFlags, String> {
        let mut flags = MappingFlags::default();
        for flag in raw {
            let (name, value) = flag
                .strip_prefix("--")
                .and_then(|s| s.split_once('='))
                .ok_or_else(|| format!("invalid flag {flag}"))?;
            flags.native.insert(
                name.to_string(),
                NativeSetting {
                    raw: value.to_string(),
                    value: ConfigValue::Scalar(value.to_string()),
                },
            );
        }
        Ok(flags)
    }

    #[test]
    fn parses_mapping_sections_and_rejects_malformed_entries() {
        let label = |s: &str| {
            if s.starts_with("//") {
                Ok(s.to_string())
            } else {
                Err(format!("invalid label {s}"))
            }
        };
        let parsed = PlatformMapping::parse(
            "# comment\nplatforms:\n//:a\n--cpu=one\nflags:\n--cpu=two\n//:b\n",
            &label,
            &parse_flags,
        )
        .unwrap();
        let mut cfg = BuildConfigurationKey::target("one", "fastbuild");
        cfg.platforms.push("//:a".into());
        assert_eq!(parsed.map(&cfg).unwrap().cpu, "one");
        cfg.platforms.clear();
        cfg.cpu = "two".into();
        assert_eq!(parsed.map(&cfg).unwrap().platforms[..], ["//:b"]);
        for invalid in [
            "unknown:\n",
            "platforms:\n//:a\n",
            "flags:\n--cpu=one\n",
            "platforms:\n//:a\n--cpu=one\n//:a\n--cpu=two\n",
            "flags:\n--cpu=one\n//:a\n--cpu=one\n//:b\n",
        ] {
            assert!(
                PlatformMapping::parse(invalid, &label, &parse_flags).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn mapped_flags_override_transitioned_native_values() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        cfg.platforms.push("//:a".into());
        let list = zel_analysis::starlark_rule::mk_list(vec![Value::String("-old".into())]);
        zel_analysis::transition::set_setting(&mut cfg, "//command_line_option:copt", &list)
            .unwrap();
        let mapping = PlatformMapping {
            platforms: BTreeMap::from([(
                "//:a".into(),
                MappingFlags {
                    native: BTreeMap::from([(
                        "copt".into(),
                        NativeSetting {
                            raw: "-new".into(),
                            value: ConfigValue::List(vec!["-new".into()]),
                        },
                    )]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let mapped = mapping.map(&cfg).unwrap();
        assert_eq!(
            mapped.build_options().get("copt"),
            Some(&ConfigValue::List(vec!["-new".into()]))
        );
        assert_eq!(mapping.map(&mapped).unwrap(), mapped);
    }

    #[test]
    fn map_is_memoized_per_configuration() {
        let label = |s: &str| Ok(s.to_string());
        let mapping =
            PlatformMapping::parse("flags:\n--cpu=two\n//:b\n", &label, &parse_flags).unwrap();
        let debug_before = format!("{mapping:?}");
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        cfg.cpu = "two".into();
        let first = mapping.map(&cfg).unwrap();
        assert_eq!(mapping.memo_stats(), (0, 1));
        for _ in 0..3 {
            assert_eq!(mapping.map(&cfg).unwrap(), first);
        }
        assert_eq!(mapping.memo_stats(), (3, 1));
        cfg.cpu = "three".into();
        mapping.map(&cfg).unwrap();
        assert_eq!(mapping.memo_stats(), (3, 2));
        // The memo is not part of the mapping's identity or its `Debug` output (fingerprint).
        assert_eq!(mapping, mapping.clone());
        assert_eq!(format!("{mapping:?}"), debug_before);
    }
}
