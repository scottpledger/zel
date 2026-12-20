// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::dynamic::{Msg, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;

#[derive(Clone)]
struct Input {
    path: String,
    files: Vec<Msg>,
    runfiles: bool,
}

enum Entry {
    Input(Input),
    Set(Msg),
    Symlinks(Msg),
}

#[derive(Default)]
struct Reconstructor {
    entries: HashMap<i64, Entry>,
    hash: String,
    workspace: String,
    sibling: bool,
}

fn ids(message: &Msg, field: &str) -> Vec<i64> {
    message
        .values(field)
        .iter()
        .map(|value| match value {
            Value::UInt(id) => *id as i64,
            Value::Int(id) => *id,
            _ => unreachable!(),
        })
        .collect()
}

impl Reconstructor {
    fn input(&self, id: i64) -> Result<&Input, String> {
        match self.entries.get(&id) {
            Some(Entry::Input(input)) => Ok(input),
            _ => Err(format!("unknown input id {id}")),
        }
    }

    fn set(&self, id: i64, symlinks: bool) -> Result<&Msg, String> {
        match self.entries.get(&id) {
            Some(Entry::Set(set)) if !symlinks => Ok(set),
            Some(Entry::Symlinks(set)) if symlinks => Ok(set),
            _ => Err(format!(
                "unknown {} set id {id}",
                if symlinks { "symlink" } else { "input" }
            )),
        }
    }

    fn postorder(&self, id: i64, symlinks: bool) -> Result<Vec<i64>, String> {
        if id == 0 {
            return Ok(Vec::new());
        }
        let mut stack = vec![(id, false)];
        let mut seen = HashSet::new();
        let mut ordered = Vec::new();
        while let Some((id, expanded)) = stack.pop() {
            if expanded {
                ordered.push(id);
            } else if seen.insert(id) {
                stack.push((id, true));
                for child in ids(self.set(id, symlinks)?, "transitive_set_ids")
                    .into_iter()
                    .rev()
                {
                    stack.push((child, false));
                }
            }
        }
        Ok(ordered)
    }

    fn inputs(&self, id: i64) -> Result<Vec<&Input>, String> {
        let mut seen = HashSet::new();
        let mut inputs = Vec::new();
        for set in self.postorder(id, false)? {
            for input in ids(self.set(set, false)?, "input_ids") {
                if seen.insert(input) {
                    inputs.push(self.input(input)?);
                }
            }
        }
        Ok(inputs)
    }

    fn digest(&self, message: &Msg) -> Msg {
        let mut digest = message.clone();
        digest.set_str("hash_function_name", &self.hash);
        digest
    }

    fn file(&self, message: &Msg, path: String) -> Msg {
        let mut file = Msg::new("tools.protos.File");
        file.set_str("path", path);
        if let Some(digest) = message.get_msg("digest") {
            file.set_msg("digest", self.digest(digest));
        }
        file
    }

    fn runfiles_path(&self, exec: &str) -> Result<(bool, String), String> {
        const ROOTS: [&str; 4] = ["bin", "genfiles", "testlogs", "coverage-metadata"];
        let mut path = exec;
        if let Some(rest) = path
            .strip_prefix("bazel-out/")
            .or_else(|| path.strip_prefix("blaze-out/"))
        {
            let parts: Vec<&str> = rest.splitn(4, '/').collect();
            if parts.len() >= 3 && ROOTS.contains(&parts[1]) {
                // <config>/<root>/<path>
                path = rest
                    .splitn(3, '/')
                    .nth(2)
                    .ok_or("invalid generated runfiles path")?;
            } else if self.sibling && parts.len() == 4 && ROOTS.contains(&parts[2]) {
                // Sibling layout: <repo>/<config>/<root>/<path>
                return Ok((false, format!("{}/{}", parts[0], parts[3])));
            }
            // Otherwise (e.g. `bazel-out/stable-status.txt` from `ctx.info_file`) the
            // path is treated like a source path, as Bazel's reconstructor does.
        }
        if self.sibling {
            if let Some(path) = path.strip_prefix("../") {
                let (repo, relative) = path
                    .split_once('/')
                    .ok_or("invalid external runfiles path")?;
                return Ok((false, format!("{repo}/{relative}")));
            }
        } else if let Some(external) = path.strip_prefix("external/") {
            return Ok((false, external.to_owned()));
        }
        Ok((true, format!("{}/{path}", self.workspace)))
    }

    fn symlink_files(&self, path: &str, target: i64) -> Result<Vec<Msg>, String> {
        if target == 0 {
            let mut file = Msg::new("tools.protos.File");
            file.set_str("path", path);
            return Ok(vec![file]);
        }
        let input = self.input(target)?;
        input
            .files
            .iter()
            .map(|file| {
                let mut file = file.clone();
                let suffix = file
                    .get_str("path")
                    .strip_prefix(&input.path)
                    .ok_or("directory file is not beneath its directory")?;
                file.set_str("path", format!("{path}{suffix}"));
                Ok(file)
            })
            .collect()
    }

    fn symlinks(
        &self,
        tree: &Msg,
        root: bool,
        files: &mut OrderedFiles,
        has_workspace: &mut bool,
    ) -> Result<(), String> {
        let id = tree.get_i64(if root {
            "root_symlinks_id"
        } else {
            "symlinks_id"
        });
        for id in self.postorder(id, true)? {
            for value in self.set(id, true)?.values("direct_entries") {
                let Value::MapEntry(key, target) = value else {
                    unreachable!()
                };
                let Value::Str(key) = &**key else {
                    unreachable!()
                };
                let target = match &**target {
                    Value::UInt(id) => *id as i64,
                    Value::Int(id) => *id,
                    _ => unreachable!(),
                };
                let relative = if root {
                    key.clone()
                } else if let Some(path) = key.strip_prefix("../") {
                    path.to_owned()
                } else {
                    format!("{}/{key}", self.workspace)
                };
                *has_workspace |= relative.starts_with(&format!("{}/", self.workspace));
                for file in
                    self.symlink_files(&format!("{}/{relative}", tree.get_str("path")), target)?
                {
                    files.insert(file);
                }
            }
        }
        Ok(())
    }

    fn runfiles(&self, tree: &Msg) -> Result<Input, String> {
        let mut files = OrderedFiles::default();
        let mut has_workspace = false;
        self.symlinks(tree, false, &mut files, &mut has_workspace)?;
        let mut seen_files = HashSet::new();
        for input in self.inputs(tree.get_i64("input_set_id"))? {
            if input.runfiles {
                return Err("nested runfiles trees are not allowed".into());
            }
            has_workspace |= self.runfiles_path(&input.path)?.0;
            for file in &input.files {
                if !seen_files.insert(file.encode_to_vec()) {
                    continue;
                }
                let (_, relative) = self.runfiles_path(file.get_str("path"))?;
                let mut file = file.clone();
                file.set_str("path", format!("{}/{relative}", tree.get_str("path")));
                files.insert(file);
            }
        }
        for value in tree.values("empty_files") {
            let Value::Str(path) = value else {
                unreachable!()
            };
            let relative = path
                .strip_prefix("../")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}/{path}", self.workspace));
            let mut file = Msg::new("tools.protos.File");
            file.set_str("path", format!("{}/{relative}", tree.get_str("path")));
            files.insert(file);
        }
        self.symlinks(tree, true, &mut files, &mut has_workspace)?;
        if let Some(manifest) = tree.get_msg("repo_mapping_manifest") {
            // Bazel keeps the manifest digest as-is (without restoring the hash function).
            let mut file = Msg::new("tools.protos.File");
            file.set_str("path", format!("{}/_repo_mapping", tree.get_str("path")));
            if let Some(digest) = manifest.get_msg("digest") {
                file.set_msg("digest", digest.clone());
            }
            files.insert(file);
        }
        if !has_workspace {
            let mut file = Msg::new("tools.protos.File");
            file.set_str(
                "path",
                format!("{}/{}/.runfile", tree.get_str("path"), self.workspace),
            );
            files.insert(file);
        }
        Ok(Input {
            path: tree.get_str("path").to_owned(),
            files: files.files,
            runfiles: true,
        })
    }

    fn spawn(&self, spawn: &Msg) -> Result<Msg, String> {
        let mut result = Msg::new("tools.protos.SpawnExec");
        for value in spawn.values("args") {
            let Value::Str(arg) = value else {
                unreachable!()
            };
            result.set_str("command_args", arg);
        }
        for env in spawn.get_msgs("env_vars") {
            result.set_msg("environment_variables", env.clone());
        }
        for field in ["platform", "metrics"] {
            if let Some(value) = spawn.get_msg(field) {
                result.set_msg(field, value.clone());
            }
        }
        for field in [
            "target_label",
            "mnemonic",
            "status",
            "runner",
            "executor_hostname",
        ] {
            result.set_str(field, spawn.get_str(field));
        }
        for field in ["cache_hit", "remotable", "cacheable", "remote_cacheable"] {
            result.set_bool(field, spawn.get_bool(field));
        }
        for field in ["exit_code", "timeout_millis"] {
            result.set_int(field, spawn.get_i64(field));
        }
        if let Some(digest) = spawn.get_msg("digest") {
            result.set_msg("digest", self.digest(digest));
        }
        let mut inputs = BTreeMap::new();
        for input in self.inputs(spawn.get_i64("input_set_id"))? {
            for file in &input.files {
                inputs.insert(file.get_str("path").to_owned(), file.clone());
            }
        }
        let mut tools = HashSet::new();
        for input in self.inputs(spawn.get_i64("tool_set_id"))? {
            for file in &input.files {
                let path = file.get_str("path");
                tools.insert(path);
                // Bazel's tool set is a subset of the input set, but Zel's writer
                // lists tools only in `tool_set_id`; include them either way.
                inputs
                    .entry(path.to_owned())
                    .or_insert_with(|| file.clone());
            }
        }
        for (path, mut file) in inputs {
            if tools.contains(path.as_str()) {
                file.set_bool("is_tool", true);
            }
            result.set_msg("inputs", file);
        }
        let mut listed = BTreeSet::new();
        for output in spawn.get_msgs("outputs") {
            match output.which_oneof("type") {
                Some("output_id") => {
                    let input = self.input(output.get_i64("output_id"))?;
                    listed.insert(input.path.clone());
                    for file in &input.files {
                        result.set_msg("actual_outputs", file.clone());
                    }
                }
                Some("invalid_output_path") => {
                    listed.insert(output.get_str("invalid_output_path").to_owned());
                }
                _ => return Err("unknown compact output type".into()),
            }
        }
        for path in listed {
            result.set_str("listed_outputs", path);
        }
        Msg::decode("tools.protos.SpawnExec", &result.encode_to_vec()).map_err(|e| e.to_string())
    }

    fn add(&mut self, id: i64, entry: Entry) -> Result<(), String> {
        if id != 0 && self.entries.insert(id, entry).is_some() {
            return Err(format!("duplicate compact entry id {id}"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct OrderedFiles {
    files: Vec<Msg>,
    positions: HashMap<String, usize>,
}

impl OrderedFiles {
    fn insert(&mut self, file: Msg) {
        let path = file.get_str("path").to_owned();
        if let Some(&index) = self.positions.get(&path) {
            self.files[index] = file;
        } else {
            self.positions.insert(path, self.files.len());
            self.files.push(file);
        }
    }
}

pub(crate) fn read<R: Read>(input: &mut R) -> Result<Vec<Msg>, String> {
    let mut spawns = Vec::new();
    read_each(input, &mut |spawn| {
        spawns.push(spawn);
        Ok(())
    })?;
    Ok(spawns)
}

/// Reconstructs spawns one at a time, handing each to `emit` as soon as it is built.
pub(crate) fn read_each<R: Read>(
    input: &mut R,
    emit: &mut dyn FnMut(Msg) -> Result<(), String>,
) -> Result<(), String> {
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(input)
        .map_err(|e| format!("invalid zstd frame: {e}"))?;
    let mut reconstructor = Reconstructor::default();
    let mut first = true;
    while let Some(bytes) = crate::delimited::read(&mut decoder).map_err(|e| e.to_string())? {
        let entry = Msg::decode("tools.protos.ExecLogEntry", &bytes).map_err(|e| e.to_string())?;
        let id = entry.get_i64("id");
        let kind = entry
            .which_oneof("type")
            .ok_or("unknown compact entry type")?;
        let payload = entry.get_msg(kind).ok_or("missing compact entry payload")?;
        match kind {
            "invocation" => {
                if !first {
                    return Err("invocation must be the first compact entry".into());
                }
                reconstructor.hash = payload.get_str("hash_function_name").to_owned();
                reconstructor.workspace =
                    payload.get_str("workspace_runfiles_directory").to_owned();
                reconstructor.sibling = payload.get_bool("sibling_repository_layout");
            }
            "file" => {
                let path = payload.get_str("path").to_owned();
                let file = reconstructor.file(payload, path.clone());
                reconstructor.add(
                    id,
                    Entry::Input(Input {
                        path,
                        files: vec![file],
                        runfiles: false,
                    }),
                )?;
            }
            "directory" => {
                let path = payload.get_str("path").to_owned();
                let files = payload
                    .get_msgs("files")
                    .iter()
                    .map(|file| {
                        reconstructor.file(file, format!("{path}/{}", file.get_str("path")))
                    })
                    .collect();
                reconstructor.add(
                    id,
                    Entry::Input(Input {
                        path,
                        files,
                        runfiles: false,
                    }),
                )?;
            }
            "unresolved_symlink" => {
                let path = payload.get_str("path").to_owned();
                let mut file = Msg::new("tools.protos.File");
                file.set_str("path", &path)
                    .set_str("symlink_target_path", payload.get_str("target_path"));
                reconstructor.add(
                    id,
                    Entry::Input(Input {
                        path,
                        files: vec![file],
                        runfiles: false,
                    }),
                )?;
            }
            "input_set" | "symlink_entry_set" => {
                let symlinks = kind == "symlink_entry_set";
                for child in ids(payload, "transitive_set_ids") {
                    reconstructor.set(child, symlinks)?;
                }
                if symlinks {
                    for value in payload.values("direct_entries") {
                        let Value::MapEntry(_, target) = value else {
                            unreachable!()
                        };
                        let Value::UInt(target) = &**target else {
                            unreachable!()
                        };
                        if *target != 0 {
                            reconstructor.input(*target as i64)?;
                        }
                    }
                    reconstructor.add(id, Entry::Symlinks(payload.clone()))?;
                } else {
                    for child in ids(payload, "input_ids") {
                        reconstructor.input(child)?;
                    }
                    reconstructor.add(id, Entry::Set(payload.clone()))?;
                }
            }
            "runfiles_tree" => {
                let input = reconstructor.runfiles(payload)?;
                reconstructor.add(id, Entry::Input(input))?;
            }
            "spawn" => emit(reconstructor.spawn(payload)?)?,
            "symlink_action" => {}
            _ => return Err(format!("unknown compact entry type {kind}")),
        }
        first = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_runfiles_paths_respect_repository_layout() {
        let sibling = Reconstructor {
            workspace: "_main".into(),
            sibling: true,
            ..Reconstructor::default()
        };
        assert_eq!(
            sibling
                .runfiles_path("bazel-out/k8-fastbuild/bin/app/generated.txt")
                .unwrap(),
            (true, "_main/app/generated.txt".into())
        );
        assert_eq!(
            sibling
                .runfiles_path("bazel-out/repo+/k8-fastbuild/bin/pkg/generated.txt")
                .unwrap(),
            (false, "repo+/pkg/generated.txt".into())
        );
        assert_eq!(
            sibling.runfiles_path("../repo+/source.txt").unwrap(),
            (false, "repo+/source.txt".into())
        );

        assert_eq!(
            sibling
                .runfiles_path("bazel-out/stable-status.txt")
                .unwrap(),
            (true, "_main/bazel-out/stable-status.txt".into())
        );

        let legacy = Reconstructor {
            workspace: "workspace".into(),
            ..Reconstructor::default()
        };
        assert_eq!(
            legacy
                .runfiles_path("bazel-out/k8-fastbuild/bin/external/repo+/generated.txt")
                .unwrap(),
            (false, "repo+/generated.txt".into())
        );
        assert_eq!(
            legacy.runfiles_path("external/repo+/source.txt").unwrap(),
            (false, "repo+/source.txt".into())
        );
    }
}
