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

//! `--experimental_workspace_rules_log_file` (`WorkspaceRuleModule`): length-delimited
//! `workspace_log.WorkspaceEvent` records of the `repository_ctx` / `module_ctx` operations.

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use zel_proto::dynamic::{Msg, Value as PbValue};

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Opens (truncating) or closes the log of the running command.
pub fn set_log_file(path: Option<&Path>) -> std::io::Result<()> {
    let file = match path {
        Some(p) => {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            Some(std::fs::File::create(p)?)
        }
        None => None,
    };
    *LOG.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = file;
    Ok(())
}

/// Whether events are being logged (lets callers skip building them).
pub fn enabled() -> bool {
    LOG.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

/// Appends `event` as a length-delimited record.
pub fn write(event: &Msg) {
    let bytes = event.encode_to_vec();
    let mut record = Vec::with_capacity(bytes.len() + 5);
    let mut n = bytes.len() as u64;
    while n >= 0x80 {
        record.push((n as u8 & 0x7f) | 0x80);
        n >>= 7;
    }
    record.push(n as u8);
    record.extend_from_slice(&bytes);
    if let Some(f) = LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        let _ = f.write_all(&record);
    }
}

/// Builds a `WorkspaceEvent` with its `location` and `context` and the sub-message `kind`
/// (the oneof field, e.g. `execute_event`).
pub fn event(location: &str, context: &str, kind: &str, details: Msg) -> Msg {
    let mut e = Msg::new("workspace_log.WorkspaceEvent");
    e.set_str("location", location);
    e.set_str("context", context);
    e.set_msg(kind, details);
    e
}

/// Adds `key -> value` to the `map<string, string>` field `name`.
pub fn put(m: &mut Msg, name: &str, key: &str, value: &str) {
    m.put_map(
        name,
        PbValue::Str(key.to_string()),
        PbValue::Str(value.to_string()),
    );
}
