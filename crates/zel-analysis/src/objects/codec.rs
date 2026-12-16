//! Serialization of the host objects behind Starlark `Host(kind, id)` handles.
//!
//! Handles are indices into this process's object table, so they cannot cross processes. The
//! codec writes the *object* (artifact, runfiles, ...) and re-interns it on restore, producing a
//! handle valid in the restoring process. Kinds that are tied to a running rule evaluation
//! (`ctx`, `actions`, `args`, ...) have no codec.

use super::*;
use zel_starlark::{HostCodec, Value};
use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};

/// Installs the codec with `zel-starlark`. Idempotent; call before serializing or restoring any
/// value that may contain host objects.
pub fn register_host_codec() {
    zel_starlark::set_host_codec(HostCodec {
        encode: encode_host,
        decode: decode_host,
    });
}

fn unsupported(kind: &str) -> SerializationError {
    SerializationError::no_codec(format!(
        "host object of kind '{kind}' (tied to a running rule evaluation or process-local state)"
    ))
}

fn index_of(id: &str) -> Result<usize> {
    id.parse()
        .map_err(|_| SerializationError::malformed(format!("host id '{id}'")))
}

fn encode_host(kind: &str, id: &str, w: &mut Writer) -> Result<()> {
    let idx = index_of(id)?;
    match kind {
        "file" => {
            let (artifact, tree_relative_path) = {
                let t = table().lock().unwrap();
                match t.items.get(idx) {
                    Some(Obj::File(a)) => (
                        a.clone(),
                        t.tree_rel.get(a.exec_path.path_string()).cloned(),
                    ),
                    _ => return Err(unsupported(kind)),
                }
            };
            artifact.encode(w)?;
            tree_relative_path.encode(w)
        }
        "runfiles" => {
            let runfiles = {
                let t = table().lock().unwrap();
                match t.items.get(idx) {
                    Some(Obj::Runfiles(r)) => r.clone(),
                    _ => return Err(unsupported(kind)),
                }
            };
            runfiles.encode(w)
        }
        "target" => {
            let target = {
                let t = table().lock().unwrap();
                match t.items.get(idx) {
                    Some(Obj::Target(c)) => c.clone(),
                    _ => return Err(unsupported(kind)),
                }
            };
            crate::serialization::encode_target_ref(&target, w)
        }
        "expanded_directory" => {
            let (directory, children) = {
                let t = table().lock().unwrap();
                match t.items.get(idx) {
                    Some(Obj::ExpandedDirectory {
                        directory,
                        children,
                    }) => (directory.clone(), children.clone()),
                    _ => return Err(unsupported(kind)),
                }
            };
            directory.encode(w)?;
            children.encode(w)
        }
        "analysis_failure" => {
            let (label, message) = {
                let t = table().lock().unwrap();
                match t.items.get(idx) {
                    Some(Obj::AnalysisFailure { label, message }) => {
                        (label.clone(), message.clone())
                    }
                    _ => return Err(unsupported(kind)),
                }
            };
            label.encode(w)?;
            message.encode(w)
        }
        _ => Err(unsupported(kind)),
    }
}

fn decode_host(kind: &str, r: &mut Reader<'_>) -> Result<Value> {
    match kind {
        "file" => {
            let artifact = Artifact::decode(r)?;
            Ok(match Option::<String>::decode(r)? {
                Some(rel) => tree_file_value(&artifact, rel),
                None => file_value(&artifact),
            })
        }
        "runfiles" => Ok(runfiles_value(Runfiles::decode(r)?)),
        "target" => Ok(target_value(crate::serialization::decode_target_ref(r)?)),
        "expanded_directory" => {
            let directory = Artifact::decode(r)?;
            let children = Vec::<Value>::decode(r)?;
            Ok(expanded_directory_value(directory, children))
        }
        "analysis_failure" => {
            let label = Label::decode(r)?;
            let message = String::decode(r)?;
            Ok(analysis_failure_value(label, message))
        }
        other => Err(SerializationError::malformed(format!(
            "unknown host object kind '{other}'"
        ))),
    }
}
