//! Skyframe value serialization and remote analysis caching ("Skycache").
//!
//! The Rust counterpart of Bazel's `lib/skyframe/serialization` package:
//!
//! | Bazel                                   | zel                                              |
//! |-----------------------------------------|--------------------------------------------------|
//! | `ObjectCodec` / `@AutoCodec`            | `Encode` / `Decode`, `auto_codec!` (`zel-util`)  |
//! | memoizing (de)serialization contexts    | `Writer` / `Reader` with `Arc` back-references   |
//! | `NoCodecException`                      | `SerializationError::NoCodec`                    |
//! | `FingerprintValueStore`                 | [`FingerprintValueStore`]                        |
//! | `FrontierNodeVersion`                   | [`crate::frontier::FrontierNodeVersion`]         |
//! | `SkyValueRetriever`                     | [`SkyValueRetriever`]                            |
//! | `FrontierSerializer`                    | [`FrontierSerializer`]                           |
//! | `VersionedChangesValidator`             | [`FileStateProvider`] + file dependencies        |

pub mod node;
pub mod retriever;
pub mod serializer;
pub mod state;
pub mod store;

pub use node::{decode_raw_entry, encode_entry, NodeHeader, RawEntry, StoredNode};
pub use retriever::{node_fingerprint, MissReason, RetrievalStats, SkyValueRetriever};
pub use serializer::{FrontierSerializer, UploadSummary};
pub use state::{
    collect_package_dependencies, directory_listing_fingerprint, DependencyKind, DependencyRoot,
    FileDependency, FileStateProvider, FileSystemStateProvider, PathRelocator,
};
pub use store::{
    DiskFingerprintValueStore, Fingerprint, FingerprintValueStore, InMemoryFingerprintValueStore,
    StoreError, StoreStats,
};
pub use zel_util::serialization::{
    Decode, Encode, Reader, Result, SerializationError, Writer, FORMAT_VERSION,
};

#[cfg(test)]
mod tests;
