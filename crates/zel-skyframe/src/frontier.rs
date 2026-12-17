//! Version fingerprints used to validate serialized Skyframe frontier data.

use crate::{engine::GraphSnapshotEntry, SkyKey};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Client identity attached to a frontier snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotClientId {
    pub name: String,
    pub id: i64,
}

/// Version metadata that scopes serialized analysis values to a compatible build invocation.
#[derive(Debug, Clone)]
pub struct FrontierNodeVersion {
    pub top_level_config_checksum: String,
    pub blaze_install_md5: Vec<u8>,
    pub evaluating_version: i64,
    pub distinguisher: String,
    pub use_fake_stamp_data: bool,
    pub snapshot_client_id: Option<SnapshotClientId>,
    fingerprint: [u8; 32],
}

impl FrontierNodeVersion {
    pub fn new(
        top_level_config_checksum: impl Into<String>,
        blaze_install_md5: Vec<u8>,
        evaluating_version: i64,
        distinguisher: impl Into<String>,
        use_fake_stamp_data: bool,
        snapshot_client_id: Option<SnapshotClientId>,
    ) -> Self {
        let top_level_config_checksum = top_level_config_checksum.into();
        let distinguisher = distinguisher.into();
        let fingerprint = Self::compute_fingerprint(
            &top_level_config_checksum,
            &blaze_install_md5,
            evaluating_version,
            &distinguisher,
            use_fake_stamp_data,
        );
        Self {
            top_level_config_checksum,
            blaze_install_md5,
            evaluating_version,
            distinguisher,
            use_fake_stamp_data,
            snapshot_client_id,
            fingerprint,
        }
    }

    fn compute_fingerprint(
        top_level_config_checksum: &str,
        blaze_install_md5: &[u8],
        evaluating_version: i64,
        distinguisher: &str,
        use_fake_stamp_data: bool,
    ) -> [u8; 32] {
        let mut bytes = Vec::with_capacity(
            top_level_config_checksum.len() + blaze_install_md5.len() + 8 + distinguisher.len() + 1,
        );
        bytes.extend_from_slice(top_level_config_checksum.as_bytes());
        bytes.extend_from_slice(blaze_install_md5);
        bytes.extend_from_slice(&evaluating_version.to_be_bytes());
        bytes.extend_from_slice(distinguisher.as_bytes());
        bytes.push(u8::from(use_fake_stamp_data));
        // Entries written by a different wire layout are unreachable rather than misread.
        bytes.extend_from_slice(&zel_util::serialization::FORMAT_VERSION.to_be_bytes());
        zel_util::sha256::digest(&bytes)
    }

    pub fn fingerprint(&self) -> &[u8; 32] {
        &self.fingerprint
    }

    /// Appends additional bytes to this version's precomputed fingerprint.
    pub fn concat(&self, suffix: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.fingerprint.len() + suffix.len());
        bytes.extend_from_slice(&self.fingerprint);
        bytes.extend_from_slice(suffix);
        bytes
    }

    pub fn constant_for_testing() -> Self {
        Self::new(
            "123",
            42i32.to_le_bytes().to_vec(),
            9000,
            "distinguisher",
            true,
            Some(SnapshotClientId {
                name: "for_testing".to_string(),
                id: 123,
            }),
        )
    }
}

impl PartialEq for FrontierNodeVersion {
    fn eq(&self, other: &Self) -> bool {
        self.fingerprint == other.fingerprint
    }
}

impl Eq for FrontierNodeVersion {}

impl Hash for FrontierNodeVersion {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.fingerprint.hash(state);
    }
}

/// Checks whether a snapshotted node's file dependencies are unchanged at a version horizon.
#[derive(Debug, Default)]
pub struct VersionedChangesValidator {
    changed_at: HashMap<SkyKey, i64>,
}

impl VersionedChangesValidator {
    /// Records a file or directory-listing dependency change at graph version `version`.
    pub fn record_change(&mut self, key: SkyKey, version: i64) {
        self.changed_at
            .entry(key)
            .and_modify(|recorded| *recorded = (*recorded).min(version))
            .or_insert(version);
    }

    /// A snapshot is valid at `horizon` only if no reachable file dependency changed at or
    /// before that horizon. Missing snapshot entries are treated conservatively as invalid.
    pub fn is_valid_at(
        &self,
        key: &SkyKey,
        snapshot: &HashMap<SkyKey, GraphSnapshotEntry>,
        horizon: i64,
    ) -> bool {
        let mut pending = vec![key.clone()];
        let mut visited = HashSet::new();
        while let Some(current) = pending.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            if self
                .changed_at
                .get(&current)
                .is_some_and(|changed| *changed <= horizon)
            {
                return false;
            }
            let Some(entry) = snapshot.get(&current) else {
                return false;
            };
            pending.extend(
                entry
                    .direct_deps
                    .iter()
                    .filter(|dep| {
                        matches!(
                            dep.function_name().0,
                            "FILE_STATE" | "FILE" | "DIRECTORY_LISTING_STATE"
                        )
                    })
                    .cloned(),
            );
            for dep in &entry.direct_deps {
                if matches!(
                    dep.function_name().0,
                    "FILE_STATE" | "FILE" | "DIRECTORY_LISTING_STATE"
                ) {
                    continue;
                }
                if !snapshot.contains_key(dep) {
                    return false;
                }
                pending.push(dep.clone());
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SkyFunctionName, StringSkyValue};
    use std::sync::Arc;

    fn version(client_id: i64) -> FrontierNodeVersion {
        FrontierNodeVersion::new(
            "123",
            42i32.to_le_bytes().to_vec(),
            9000,
            "distinguisher",
            true,
            Some(SnapshotClientId {
                name: "for_testing".to_string(),
                id: client_id,
            }),
        )
    }

    #[test]
    fn client_identity_does_not_change_frontier_compatibility() {
        assert_eq!(version(1), version(2));
    }

    #[test]
    fn frontier_fingerprint_includes_each_version_component() {
        let initial = version(1);
        assert_ne!(
            initial,
            FrontierNodeVersion::new(
                "other",
                42i32.to_le_bytes().to_vec(),
                9000,
                "distinguisher",
                true,
                None
            )
        );
        assert_ne!(
            initial,
            FrontierNodeVersion::new(
                "123",
                43i32.to_le_bytes().to_vec(),
                9000,
                "distinguisher",
                true,
                None
            )
        );
        assert_ne!(
            initial,
            FrontierNodeVersion::new(
                "123",
                42i32.to_le_bytes().to_vec(),
                9001,
                "distinguisher",
                true,
                None
            )
        );
        assert_ne!(
            initial,
            FrontierNodeVersion::new(
                "123",
                42i32.to_le_bytes().to_vec(),
                9000,
                "other",
                true,
                None
            )
        );
        assert_ne!(
            initial,
            FrontierNodeVersion::new(
                "123",
                42i32.to_le_bytes().to_vec(),
                9000,
                "distinguisher",
                false,
                None
            )
        );
        assert_eq!(
            initial.concat(&[1, 2]),
            [&initial.fingerprint()[..], &[1, 2]].concat()
        );
    }

    #[test]
    fn file_changes_are_invalid_at_their_version_horizon() {
        let parent = SkyKey::Custom {
            function_name: SkyFunctionName::CONFIGURED_TARGET,
            argument: "//pkg:target".to_string(),
        };
        let file = SkyKey::Custom {
            function_name: SkyFunctionName::FILE_STATE,
            argument: "pkg/input.txt".to_string(),
        };
        let entry = |deps| GraphSnapshotEntry {
            value: Arc::new(StringSkyValue(String::new())),
            direct_deps: deps,
            reverse_deps: Vec::new(),
            last_changed: 1,
        };
        let snapshot = HashMap::from([
            (parent.clone(), entry(vec![file.clone()])),
            (file.clone(), entry(vec![])),
        ]);
        let mut validator = VersionedChangesValidator::default();
        validator.record_change(file, 12);

        assert!(validator.is_valid_at(&parent, &snapshot, 11));
        assert!(!validator.is_valid_at(&parent, &snapshot, 12));
    }
}
