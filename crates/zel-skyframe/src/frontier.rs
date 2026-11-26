//! Version fingerprints used to validate serialized Skyframe frontier data.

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
