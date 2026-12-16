//! The stored form of one analyzed configured-target node and its envelope.
//!
//! Envelope layout (all integers are varints):
//!
//! ```text
//! magic "ZSKY" | format version | node key | zstd(payload) | sha256(payload)
//! payload = StoredNode
//! ```
//!
//! The key inside the envelope is compared with the requested key on read, so a fingerprint
//! collision (or a store serving the wrong entry) can never produce a wrongly keyed node; the
//! trailing digest catches truncation and corruption (`MagicBytes` / `SerializationException`).

use super::state::FileDependency;
use std::sync::Arc;
use zel_analysis::{BuildConfigurationKey, ConfiguredTarget};
use zel_cmdline::Label;
use zel_analysis::serialization::{TargetLookup, TargetLookupHandle};
use zel_rules::resolver::{AnalysisKey, AnalysisNode};
use zel_util::serialization::{
    Decode, Encode, Reader, Result, SerializationError, Writer, FORMAT_VERSION,
};

const MAGIC: &[u8; 4] = b"ZSKY";

/// Everything about a stored node except its target: enough to walk and validate the dependency
/// closure before any target is decoded (decoding needs the dependencies' targets).
#[derive(Clone)]
pub struct NodeHeader {
    pub key: AnalysisKey,
    pub all_deps: Vec<AnalysisKey>,
    pub edges: Vec<(Label, BuildConfigurationKey)>,
    /// `all_deps` entries of dependency keys that own no node (rule-level transition links).
    pub link_deps: Vec<(AnalysisKey, Vec<AnalysisKey>)>,
    /// Observations that must still hold for the node to be restorable.
    pub file_deps: Vec<FileDependency>,
}

zel_util::auto_codec!(NodeHeader {
    key,
    all_deps,
    edges,
    link_deps,
    file_deps
});

/// A configured-target node as stored remotely.
#[derive(Clone)]
pub struct StoredNode {
    pub header: NodeHeader,
    pub target: Arc<ConfiguredTarget>,
}

impl StoredNode {
    pub fn key(&self) -> &AnalysisKey {
        &self.header.key
    }

    pub fn into_analysis_node(self) -> AnalysisNode {
        AnalysisNode {
            key: self.header.key,
            target: self.target,
            all_deps: self.header.all_deps,
            edges: self.header.edges,
        }
    }
}

/// A verified entry whose target has not been decoded yet.
pub struct RawEntry {
    pub header: NodeHeader,
    target_payload: Vec<u8>,
}

impl RawEntry {
    /// Decodes the target, resolving references to other nodes through `lookup`.
    pub fn decode_target(
        &self,
        lookup: Arc<dyn TargetLookup>,
    ) -> Result<Arc<ConfiguredTarget>> {
        zel_analysis::serialization::register_host_codec_for_serialization();
        let mut r = Reader::new(&self.target_payload).with_dependency(Arc::new(
            TargetLookupHandle(lookup),
        ));
        let target = ConfiguredTarget::decode(&mut r)?;
        r.finish()?;
        Ok(Arc::new(target))
    }
}

/// Serializes `node` into a self-describing, integrity-protected entry.
pub fn encode_entry(node: &StoredNode) -> Result<Vec<u8>> {
    zel_analysis::serialization::register_host_codec_for_serialization();
    let mut target = Writer::new();
    node.target.encode(&mut target)?;
    let mut payload = Writer::new();
    node.header.encode(&mut payload)?;
    payload.write_bytes(&target.into_bytes());
    let payload = payload.into_bytes();
    let mut out = Writer::new();
    for byte in MAGIC {
        out.write_u8(*byte);
    }
    out.write_u64(u64::from(FORMAT_VERSION));
    node.header.key.encode(&mut out)?;
    out.write_bytes(&zel_util::zstd::compress(&payload));
    for byte in zel_util::sha256::digest(&payload) {
        out.write_u8(byte);
    }
    Ok(out.into_bytes())
}

/// Parses an entry, verifying magic, format version, the expected key and the payload digest.
pub fn decode_raw_entry(bytes: &[u8], expected: &AnalysisKey) -> Result<RawEntry> {
    let mut r = Reader::new(bytes);
    for expected_byte in MAGIC {
        if r.read_u8()? != *expected_byte {
            return Err(SerializationError::malformed("bad magic"));
        }
    }
    let version = r.read_u64()?;
    if version != u64::from(FORMAT_VERSION) {
        return Err(SerializationError::malformed(format!(
            "format version {version}, expected {FORMAT_VERSION}"
        )));
    }
    let key = AnalysisKey::decode(&mut r)?;
    if &key != expected {
        return Err(SerializationError::malformed("entry key mismatch"));
    }
    let compressed = r.read_bytes()?;
    let mut digest = [0u8; 32];
    for byte in &mut digest {
        *byte = r.read_u8()?;
    }
    r.finish()?;
    let payload = zel_util::zstd::decompress(&compressed)
        .map_err(|e| SerializationError::malformed(format!("decompression failed: {e}")))?;
    if zel_util::sha256::digest(&payload) != digest {
        return Err(SerializationError::malformed("payload digest mismatch"));
    }
    let mut payload_reader = Reader::new(&payload);
    let header = NodeHeader::decode(&mut payload_reader)?;
    let target_payload = payload_reader.read_bytes()?;
    payload_reader.finish()?;
    if &header.key != expected {
        return Err(SerializationError::malformed("node key mismatch"));
    }
    Ok(RawEntry {
        header,
        target_payload,
    })
}
