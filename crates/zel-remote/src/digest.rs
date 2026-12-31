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

//! Digest functions (`--digest_function`), mirroring Bazel's `DigestUtil` and
//! `DigestFunctionConverter`.

use zel_proto::reapi::{digest_function, Action, Digest, Message};
use zel_util::{blake3, md5, sha1, sha256, sha512, to_hex};

/// Supported content digest functions matching Bazel's `DigestFunctionConverter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DigestFn {
    #[default]
    Sha256,
    Sha1,
    Md5,
    Vso,
    Murmur3,
    Sha256Tree,
    Sha384,
    Sha512,
    Blake3,
    /// Bazel's `GITSHA1`: SHA-1 of a git blob. REAPI has no value for it, so requests carry
    /// `UNKNOWN` (`DigestUtil.getDigestFunctionFromHashFunction`).
    GitSha1,
}

impl TryFrom<i32> for DigestFn {
    type Error = zel_util::invalid_value::InvalidValue;

    /// Maps a REAPI `DigestFunction.Value`; `UNKNOWN` means SHA-256 (the REAPI default).
    fn try_from(val: i32) -> Result<Self, Self::Error> {
        Self::from_proto_value(val).ok_or(zel_util::invalid_value::InvalidValue)
    }
}

impl DigestFn {
    fn from_proto_value(val: i32) -> Option<Self> {
        match val {
            digest_function::UNKNOWN | digest_function::SHA256 => Some(Self::Sha256),
            digest_function::SHA1 => Some(Self::Sha1),
            digest_function::MD5 => Some(Self::Md5),
            digest_function::VSO => Some(Self::Vso),
            digest_function::MURMUR3 => Some(Self::Murmur3),
            digest_function::SHA256TREE => Some(Self::Sha256Tree),
            digest_function::SHA384 => Some(Self::Sha384),
            digest_function::SHA512 => Some(Self::Sha512),
            digest_function::BLAKE3 => Some(Self::Blake3),
            _ => None,
        }
    }

    pub fn hash(&self, data: &[u8]) -> String {
        match self {
            Self::Sha256 => sha256::hex_digest(data),
            Self::Sha1 => sha1::hex_digest(data),
            Self::Md5 => to_hex(&md5::digest(data)),
            Self::Vso => to_hex(&Self::vso_hash(data)),
            Self::Murmur3 => to_hex(&Self::murmur3_hash(data)),
            Self::Sha256Tree => to_hex(&sha256::tree_digest(data)),
            Self::Sha384 => sha512::hex_digest384(data),
            Self::Sha512 => sha512::hex_digest(data),
            Self::Blake3 => blake3::hex_digest(data),
            Self::GitSha1 => {
                let mut buf = format!("blob {}\0", data.len()).into_bytes();
                buf.extend_from_slice(data);
                sha1::hex_digest(&buf)
            }
        }
    }

    /// Digests a file without holding it in memory when the function can be computed
    /// incrementally (SHA-256, the default): a build hashes the inputs of many actions at once,
    /// and reading a 150 MB tool binary whole for each of 16 threads put 2.2 GB on the heap at
    /// the peak of a cold OpenROAD build. Other functions read the file whole.
    pub fn digest_file(&self, path: &std::path::Path) -> std::io::Result<Digest> {
        use std::io::Read;
        if !matches!(self, Self::Sha256) {
            return Ok(self.digest(&std::fs::read(path)?));
        }
        let mut file = std::fs::File::open(path)?;
        let mut hasher = sha256::Hasher::new();
        // One buffer per thread: zeroing a fresh 256 KiB one for every file cost more than
        // hashing the many small files (headers) of a build.
        thread_local! {
            static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let mut total = 0i64;
        BUF.with(|b| -> std::io::Result<()> {
            let mut buf = b.borrow_mut();
            if buf.is_empty() {
                buf.resize(256 * 1024, 0);
            }
            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                hasher.update(&buf[..n]);
                total += n as i64;
            }
            Ok(())
        })?;
        Ok(Digest {
            hash: hasher.finish_hex(),
            size_bytes: total,
        })
    }

    pub fn digest(&self, data: &[u8]) -> Digest {
        Digest {
            hash: self.hash(data),
            size_bytes: data.len() as i64,
        }
    }

    /// Expected lowercase hex digest length.
    pub fn hex_len(&self) -> usize {
        match self {
            Self::Sha256 => 64,
            Self::Sha1 | Self::GitSha1 => 40,
            Self::Md5 => 32,
            Self::Vso => 66,
            Self::Murmur3 => 32,
            Self::Sha256Tree => 64,
            Self::Sha384 => 96,
            Self::Sha512 => 128,
            Self::Blake3 => 64,
        }
    }

    /// `DigestFunction.Value` to put in REAPI requests.
    /// Bazel 9.3.2 always sends the concrete `DigestFunction.Value` (e.g. `SHA256 = 1`).
    pub fn proto_value(&self) -> i32 {
        self.enum_value()
    }

    /// Concrete `DigestFunction.Value` enum constant.
    pub fn enum_value(&self) -> i32 {
        match self {
            Self::Sha256 => digest_function::SHA256,
            Self::Sha1 => digest_function::SHA1,
            Self::Md5 => digest_function::MD5,
            Self::Vso => digest_function::VSO,
            Self::Murmur3 => digest_function::MURMUR3,
            Self::Sha256Tree => digest_function::SHA256TREE,
            Self::Sha384 => digest_function::SHA384,
            Self::Sha512 => digest_function::SHA512,
            Self::Blake3 => digest_function::BLAKE3,
            Self::GitSha1 => digest_function::UNKNOWN,
        }
    }

    /// Matches Bazel's `DigestUtil.isOldStyleDigestFunction()`: enum values 1..=7
    /// (`SHA256`, `SHA1`, `MD5`, `VSO`, `SHA384`, `SHA512`, `MURMUR3`) omit the
    /// `{digest_function}/` segment in ByteStream resource names and `DiskCache` paths.
    pub fn is_old_style(&self) -> bool {
        let v = self.enum_value();
        (0..=7).contains(&v)
    }

    /// Lowercased name inserted into ByteStream resource names and `DiskCache` subdirectories
    /// for non-old-style digest functions (`BLAKE3` -> `Some("blake3")`; old-style -> `None`).
    pub fn resource_name(&self) -> Option<&'static str> {
        if self.is_old_style() {
            None
        } else {
            match self {
                Self::Blake3 => Some("blake3"),
                Self::Sha256Tree => Some("sha256tree"),
                _ => None,
            }
        }
    }

    fn vso_hash(data: &[u8]) -> [u8; 33] {
        const BLOCK: usize = 2 * 1024 * 1024;
        let mut id = b"VSO Content Identifier Seed".to_vec();
        let blocks = data.len().div_ceil(BLOCK).max(1);
        for index in 0..blocks {
            let block =
                &data[(index * BLOCK).min(data.len())..((index + 1) * BLOCK).min(data.len())];
            let mut pages = Vec::with_capacity(32 * 32);
            for page in block.chunks(64 * 1024) {
                pages.extend_from_slice(&sha256::digest(page));
            }
            id.extend_from_slice(&sha256::digest(&pages));
            id.push(u8::from(index + 1 == blocks));
            id = sha256::digest(&id).to_vec();
        }
        let mut out = [0u8; 33];
        out[..32].copy_from_slice(&id);
        out
    }

    /// MurmurHash3 x64/128, seed zero; output words use the reference little-endian layout.
    fn murmur3_hash(data: &[u8]) -> [u8; 16] {
        const C1: u64 = 0x87c37b91114253d5;
        const C2: u64 = 0x4cf5ad432745937f;
        fn mix(mut x: u64) -> u64 {
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51afd7ed558ccd);
            x ^= x >> 33;
            x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
            x ^ (x >> 33)
        }
        let (mut h1, mut h2) = (0u64, 0u64);
        let (chunks, tail) = data.as_chunks::<16>();
        for chunk in chunks {
            let k1 = u64::from_le_bytes(chunk[..8].try_into().unwrap());
            let k2 = u64::from_le_bytes(chunk[8..].try_into().unwrap());
            h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
            h1 = h1
                .rotate_left(27)
                .wrapping_add(h2)
                .wrapping_mul(5)
                .wrapping_add(0x52dce729);
            h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
            h2 = h2
                .rotate_left(31)
                .wrapping_add(h1)
                .wrapping_mul(5)
                .wrapping_add(0x38495ab5);
        }
        let mut k1 = 0u64;
        let mut k2 = 0u64;
        for (i, byte) in tail.iter().enumerate() {
            if i < 8 {
                k1 |= u64::from(*byte) << (8 * i);
            } else {
                k2 |= u64::from(*byte) << (8 * (i - 8));
            }
        }
        if tail.len() > 8 {
            h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        }
        if !tail.is_empty() {
            h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        }
        h1 ^= data.len() as u64;
        h2 ^= data.len() as u64;
        h1 = h1.wrapping_add(h2);
        h2 = h2.wrapping_add(h1);
        h1 = mix(h1);
        h2 = mix(h2);
        h1 = h1.wrapping_add(h2);
        h2 = h2.wrapping_add(h1);
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&h1.to_le_bytes());
        out[8..].copy_from_slice(&h2.to_le_bytes());
        out
    }

    pub fn action_digest(&self, action: &Action) -> Digest {
        self.digest(&action.encode_to_vec())
    }
}

impl std::str::FromStr for DigestFn {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let normalized: String = s
            .chars()
            .filter(|c| *c != '-' && *c != '_')
            .collect::<String>()
            .to_ascii_uppercase();
        match normalized.as_str() {
            "SHA256" | "" => Ok(Self::Sha256),
            "SHA1" => Ok(Self::Sha1),
            "MD5" => Ok(Self::Md5),
            "VSO" => Ok(Self::Vso),
            "MURMUR3" => Ok(Self::Murmur3),
            "SHA256TREE" => Ok(Self::Sha256Tree),
            "SHA384" => Ok(Self::Sha384),
            "SHA512" => Ok(Self::Sha512),
            "BLAKE3" => Ok(Self::Blake3),
            "GITSHA1" => Ok(Self::GitSha1),
            _ => Err(format!("Unknown digest function: {s}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_file_matches_digest_of_the_bytes() {
        let dir = std::env::temp_dir().join(format!("zel-digest-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Empty, shorter than a chunk, and several chunks with a ragged tail.
        for len in [0usize, 5, 256 * 1024, 700_001] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let path = dir.join(format!("f{len}"));
            std::fs::write(&path, &data).unwrap();
            for f in [DigestFn::Sha256, DigestFn::Sha1, DigestFn::Blake3] {
                assert_eq!(
                    f.digest_file(&path).unwrap(),
                    f.digest(&data),
                    "{f:?} {len}"
                );
            }
        }
        assert!(DigestFn::Sha256.digest_file(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extended_digest_names_and_wire_values() {
        for (name, function, value, length) in [
            ("vso", DigestFn::Vso, digest_function::VSO, 66),
            ("murmur3", DigestFn::Murmur3, digest_function::MURMUR3, 32),
            (
                "sha256_tree",
                DigestFn::Sha256Tree,
                digest_function::SHA256TREE,
                64,
            ),
        ] {
            assert_eq!(str::parse::<DigestFn>(name).unwrap(), function);
            assert_eq!(DigestFn::try_from(value), Ok(function));
            assert_eq!(function.enum_value(), value);
            assert_eq!(function.hex_len(), length);
            assert_eq!(function.digest(b"hello").hash.len(), length);
        }
        assert!(DigestFn::Vso.is_old_style());
        assert!(DigestFn::Murmur3.is_old_style());
        assert_eq!(DigestFn::Sha256Tree.resource_name(), Some("sha256tree"));
    }

    #[test]
    fn sha256tree_official_vectors() {
        // remote-apis/build/bazel/remote/execution/v2/sha256tree_test_vectors.txt.
        for (length, expected) in [
            (
                1025,
                "36c0998b21839ef74300b9de47d96d1f62323dc81f2b4231e98ce70cd6ffe750",
            ),
            (
                2048,
                "b584996386f01793751c5cf0c39561f51b7e9924b818943b3cb2f6928cea0fa9",
            ),
            (
                2049,
                "7318d2029b0392edf4cf109edb5a086b4bdadbb7950f710a1483eb881d9e5d44",
            ),
            (
                102400,
                "0668d69e5331840d2f1823d717b7b3f5d1fdc8a09504cddb692b87ff83d50e5f",
            ),
        ] {
            let data: Vec<_> = (0..length).map(|i| (i % 251) as u8).collect();
            assert_eq!(DigestFn::Sha256Tree.hash(&data), expected);
        }
        for length in [0, 1, 1024] {
            let data = vec![42; length];
            assert_eq!(
                DigestFn::Sha256Tree.hash(&data),
                DigestFn::Sha256.hash(&data)
            );
        }
    }

    #[test]
    fn murmur3_reference_vectors() {
        assert_eq!(
            DigestFn::Murmur3.hash(b""),
            "00000000000000000000000000000000"
        );
        assert_eq!(
            DigestFn::Murmur3.hash(b"foo"),
            "6145f501578671e2877dba2be487af7e"
        );
        assert_eq!(
            DigestFn::Murmur3.hash(b"hello"),
            "029bbd41b3a7d8cb191dae486a901e5b"
        );
    }

    #[test]
    fn vso_published_page_and_block_vectors() {
        // BuildXL InterfacesTest/Hashing/VsoHashTests.cs, BlobIdsDoNotChange.
        for (length, expected) in [
            (
                0,
                "1e57cf2792a900d06c1cdfb3c453f35bc86f72788aa9724c96c929d1cc6b456a00",
            ),
            (
                1,
                "3da32150b5e69b54e7ad1765d9573bc5e6e05d3b6529556c1b4a436a76a511f400",
            ),
            (
                65535,
                "4ae1ad6462d75d117a5dafcf98167981371a4b21e1cee49d0b982de2ce01032300",
            ),
            (
                65536,
                "85840e1cb7cbfd78b464921c54c96f68c19066f20860efa8cce671b40ba5162300",
            ),
            (
                65537,
                "d92a37c547f9d5b6b7b791a24f587da8189cca14ebc8511d2482e7448763e2bd00",
            ),
            (
                2097152,
                "6dae3ed3e623aed293297c289c3d20a53083529138b7631e99920ef0d93af3cd00",
            ),
            (
                2097153,
                "1f9f3c008ea37ecb65bc5fb14a420cebb3ca72a9601ec056709a6b431f91807100",
            ),
        ] {
            let data: Vec<_> = (0..length).map(|i| (i % 256) as u8).collect();
            assert_eq!(DigestFn::Vso.hash(&data), expected, "length {length}");
        }
    }

    #[test]
    fn empty_digests_and_old_style_rules() {
        let d = DigestFn::Sha256.digest(b"");
        assert_eq!(
            d.hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(d.size_bytes, 0);
        assert_eq!(DigestFn::Sha256.proto_value(), digest_function::SHA256);
        assert_eq!(DigestFn::Sha256.resource_name(), None);

        assert_eq!(
            DigestFn::Md5.digest(b"").hash,
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        // MD5 (enum 3 <= 7) is old-style in Bazel: resource_name is None!
        assert!(DigestFn::Md5.is_old_style());
        assert_eq!(DigestFn::Md5.resource_name(), None);

        assert!(DigestFn::Sha1.is_old_style());
        assert_eq!(DigestFn::Sha1.resource_name(), None);
        assert!(DigestFn::Sha384.is_old_style());
        assert!(DigestFn::Sha512.is_old_style());

        // BLAKE3 (enum 9 > 7) includes `blake3` in ByteStream resource names and DiskCache paths.
        assert!(!DigestFn::Blake3.is_old_style());
        assert_eq!(DigestFn::Blake3.resource_name(), Some("blake3"));
        assert_eq!(
            DigestFn::Blake3.digest(b"").hash,
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }

    #[test]
    fn parse_all_supported_digest_functions() {
        assert_eq!(str::parse::<DigestFn>("sha256").unwrap(), DigestFn::Sha256);
        assert_eq!(str::parse::<DigestFn>("SHA-256").unwrap(), DigestFn::Sha256);
        assert_eq!(str::parse::<DigestFn>("MD5").unwrap(), DigestFn::Md5);
        assert_eq!(str::parse::<DigestFn>("sha1").unwrap(), DigestFn::Sha1);
        assert_eq!(str::parse::<DigestFn>("sha384").unwrap(), DigestFn::Sha384);
        assert_eq!(str::parse::<DigestFn>("sha512").unwrap(), DigestFn::Sha512);
        assert_eq!(str::parse::<DigestFn>("blake3").unwrap(), DigestFn::Blake3);
        assert_eq!(
            str::parse::<DigestFn>("gitsha1").unwrap(),
            DigestFn::GitSha1
        );
        assert_eq!(
            DigestFn::GitSha1.hash(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert!(DigestFn::GitSha1.is_old_style());
        assert!(str::parse::<DigestFn>("nope").is_err());
    }
}
