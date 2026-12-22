//! Pure Rust hashing (MD5, SHA-1, SHA-256, SHA-384, SHA-512), hex/base64 helpers and
//! Subresource Integrity style [`Checksum`] parsing/verification.

use std::fmt;

// ---------------------------------------------------------------------------
// Hex helpers
// ---------------------------------------------------------------------------

/// Lowercase hex encoding.
pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

/// Decode a hex string (either case). Returns `None` on odd length or bad digit.
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks(2) {
        out.push((val(pair[0])? << 4) | val(pair[1])?);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Base64
// ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 encoding with padding.
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((*chunk.get(1).unwrap_or(&0) as u32) << 8)
            | (*chunk.get(2).unwrap_or(&0) as u32);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Base64 decode; accepts standard or URL-safe alphabet, with or without padding.
pub fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("invalid base64 character '{}'", c as char)),
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if s.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Digests
// ---------------------------------------------------------------------------

/// Hash algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Algorithm {
    Md5,
    Sha1,
    Sha256,
    Sha384,
    Sha512,
    Blake3,
}

impl Algorithm {
    pub fn name(self) -> &'static str {
        match self {
            Algorithm::Md5 => "md5",
            Algorithm::Sha1 => "sha1",
            Algorithm::Sha256 => "sha256",
            Algorithm::Sha384 => "sha384",
            Algorithm::Sha512 => "sha512",
            Algorithm::Blake3 => "blake3",
        }
    }
    pub fn digest_len(self) -> usize {
        match self {
            Algorithm::Md5 => 16,
            Algorithm::Sha1 => 20,
            Algorithm::Sha256 => 32,
            Algorithm::Sha384 => 48,
            Algorithm::Sha512 => 64,
            Algorithm::Blake3 => 32,
        }
    }
    pub fn from_name(s: &str) -> Option<Algorithm> {
        match s.to_ascii_lowercase().as_str() {
            "md5" => Some(Algorithm::Md5),
            "sha1" | "sha-1" => Some(Algorithm::Sha1),
            "sha256" | "sha-256" => Some(Algorithm::Sha256),
            "sha384" | "sha-384" => Some(Algorithm::Sha384),
            "sha512" | "sha-512" => Some(Algorithm::Sha512),
            "blake3" | "blake-3" => Some(Algorithm::Blake3),
            _ => None,
        }
    }
    pub fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Algorithm::Md5 => md5(data).to_vec(),
            Algorithm::Sha1 => sha1(data).to_vec(),
            Algorithm::Sha256 => sha256(data).to_vec(),
            Algorithm::Sha384 => sha384(data).to_vec(),
            Algorithm::Sha512 => sha512(data).to_vec(),
            Algorithm::Blake3 => blake3(data).to_vec(),
        }
    }
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    zel_util::md5::digest(data)
}

pub fn sha1(data: &[u8]) -> [u8; 20] {
    zel_util::sha1::digest(data)
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    zel_util::sha256::digest(data)
}

pub fn sha512(data: &[u8]) -> [u8; 64] {
    zel_util::sha512::digest(data)
}

pub fn sha384(data: &[u8]) -> [u8; 48] {
    zel_util::sha512::digest384(data)
}

pub fn blake3(data: &[u8]) -> [u8; 32] {
    zel_util::blake3::digest(data)
}

pub fn blake3_hex(data: &[u8]) -> String {
    to_hex(&blake3(data))
}

pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&sha256(data))
}
pub fn sha1_hex(data: &[u8]) -> String {
    to_hex(&sha1(data))
}
pub fn md5_hex(data: &[u8]) -> String {
    to_hex(&md5(data))
}

// ---------------------------------------------------------------------------
// Checksum
// ---------------------------------------------------------------------------

/// An expected checksum: algorithm + raw digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checksum {
    pub algorithm: Algorithm,
    pub digest: Vec<u8>,
}

impl Checksum {
    /// Parse a Subresource Integrity string (`sha256-<base64>`, also sha1/sha384/sha512/blake3).
    pub fn parse_integrity(s: &str) -> Result<Checksum, String> {
        let unsupported = || {
            format!(
                "Unsupported checksum algorithm: '{}' (expected SHA-1, SHA-256, SHA-384, SHA-512, or BLAKE3)",
                s
            )
        };
        let (algo, b64) = s.split_once('-').ok_or_else(unsupported)?;
        let (algorithm, key_name) = match algo {
            "sha1" => (Algorithm::Sha1, "SHA-1"),
            "sha256" => (Algorithm::Sha256, "SHA-256"),
            "sha384" => (Algorithm::Sha384, "SHA-384"),
            "sha512" => (Algorithm::Sha512, "SHA-512"),
            "blake3" => (Algorithm::Blake3, "BLAKE3"),
            _ => return Err(unsupported()),
        };
        if b64.is_empty() || b64.chars().any(char::is_whitespace) {
            return Err(format!("Invalid {} SRI checksum '{}'", key_name, s));
        }
        let digest = base64_decode(b64).map_err(|_| format!("Invalid base64 '{}'", b64))?;
        if digest.len() != algorithm.digest_len() {
            return Err(format!("Invalid {} SRI checksum '{}'", key_name, s));
        }
        Ok(Checksum { algorithm, digest })
    }

    /// Parse a hex digest. If `algorithm` is None, it's inferred from length (40 -> sha1,
    /// 64 -> sha256, 96 -> sha384, 128 -> sha512).
    pub fn parse_hex(s: &str, algorithm: Option<Algorithm>) -> Result<Checksum, String> {
        let t = s.trim();
        let digest = from_hex(t).ok_or_else(|| format!("Invalid hex checksum '{}'", s))?;
        let algorithm = match algorithm {
            Some(a) => a,
            None => match digest.len() {
                20 => Algorithm::Sha1,
                32 => Algorithm::Sha256,
                48 => Algorithm::Sha384,
                64 => Algorithm::Sha512,
                n => {
                    return Err(format!(
                        "Invalid hex checksum '{}': unexpected length {}",
                        s,
                        n * 2
                    ))
                }
            },
        };
        if digest.len() != algorithm.digest_len() {
            return Err(format!(
                "Invalid {} checksum '{}': expected {} hex characters",
                algorithm.name(),
                s,
                algorithm.digest_len() * 2
            ));
        }
        Ok(Checksum { algorithm, digest })
    }

    /// Parse a sha256 hex string.
    pub fn sha256_hex(s: &str) -> Result<Checksum, String> {
        Checksum::parse_hex(s, Some(Algorithm::Sha256))
    }

    pub fn hex(&self) -> String {
        to_hex(&self.digest)
    }

    pub fn to_integrity(&self) -> String {
        format!("{}-{}", self.algorithm.name(), base64_encode(&self.digest))
    }

    pub fn matches(&self, data: &[u8]) -> bool {
        self.algorithm.digest(data) == self.digest
    }

    /// Verify `data`; the error mimics Bazel's checksum mismatch message.
    pub fn verify(&self, data: &[u8]) -> Result<(), String> {
        let actual = self.algorithm.digest(data);
        if actual == self.digest {
            Ok(())
        } else {
            Err(format!(
                "Checksum was {} but wanted {}",
                to_hex(&actual),
                self.hex()
            ))
        }
    }
}

impl std::str::FromStr for Checksum {
    type Err = String;

    /// Parse either an integrity string or a bare hex digest.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.contains('-') {
            Checksum::parse_integrity(s)
        } else {
            Checksum::parse_hex(s, None)
        }
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_integrity())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn sha1_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha384_512_vectors() {
        assert_eq!(
            to_hex(&sha384(b"abc")),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        assert_eq!(
            to_hex(&sha512(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        assert_eq!(
            to_hex(&sha512(b"")),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );
    }

    #[test]
    fn padding_boundaries() {
        // lengths around block boundaries should not panic and be deterministic
        for n in [55usize, 56, 63, 64, 65, 111, 112, 119, 120, 127, 128, 129] {
            let d = vec![7u8; n];
            assert_eq!(sha256(&d), sha256(&d));
            assert_eq!(sha512(&d).len(), 64);
            assert_eq!(md5(&d).len(), 16);
        }
    }

    #[test]
    fn hex_roundtrip() {
        assert_eq!(to_hex(&[0, 255, 16]), "00ff10");
        assert_eq!(from_hex("00FF10"), Some(vec![0, 255, 16]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn base64_roundtrip() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_decode("Zg==").unwrap(), b"f");
        assert_eq!(base64_decode("Zg").unwrap(), b"f");
        assert_eq!(base64_decode("Zm9vYg").unwrap(), b"foob");
        assert!(base64_decode("Z$").is_err());
        assert!(base64_decode("Z").is_err());
        for n in 0..20 {
            let d: Vec<u8> = (0..n).map(|i| (i * 37) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&d)).unwrap(), d);
        }
    }

    #[test]
    fn integrity_parse_and_verify() {
        let c = Checksum::parse_integrity("sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=")
            .unwrap();
        assert_eq!(c.algorithm, Algorithm::Sha256);
        assert_eq!(
            c.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(c.verify(b"abc").is_ok());
        let err = c.verify(b"abd").unwrap_err();
        assert!(err.contains("Checksum was") && err.contains("but wanted"));
        // no padding tolerated
        assert!(
            Checksum::parse_integrity("sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0").is_ok()
        );
        assert_eq!(
            c.to_integrity(),
            "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="
        );
    }

    #[test]
    fn integrity_all_algorithms() {
        for a in [
            Algorithm::Sha1,
            Algorithm::Sha256,
            Algorithm::Sha384,
            Algorithm::Sha512,
            Algorithm::Blake3,
        ] {
            let s = format!("{}-{}", a.name(), base64_encode(&a.digest(b"hello")));
            let c = Checksum::parse_integrity(&s).unwrap();
            assert!(c.matches(b"hello"));
            assert!(!c.matches(b"hellO"));
            assert_eq!(str::parse::<Checksum>(&s).unwrap(), c);
        }
    }

    #[test]
    fn blake3_official_vectors_and_multi_token_sri_rejection() {
        assert_eq!(
            blake3_hex(b""),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            blake3_hex(b"abc"),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        let vec_input = |len: usize| -> Vec<u8> { (0..len).map(|i| (i % 251) as u8).collect() };
        assert_eq!(
            blake3_hex(&vec_input(1024)),
            "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7"
        );
        assert_eq!(
            blake3_hex(&vec_input(1025)),
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"
        );
        assert_eq!(
            blake3_hex(&vec_input(2048)),
            "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a"
        );
        // Verify multi-chunk Merkle parent reduction consistency across 3 and 4 chunks.
        assert_eq!(blake3(&vec_input(2049)).len(), 32);
        assert_ne!(blake3(&vec_input(2049)), blake3(&vec_input(2048)));
        assert_ne!(blake3(&vec_input(4096)), blake3(&vec_input(3072)));

        let b3_abc = format!("blake3-{}", base64_encode(&blake3(b"abc")));
        let c = Checksum::parse_integrity(&b3_abc).unwrap();
        assert_eq!(c.algorithm, Algorithm::Blake3);
        assert!(c.verify(b"abc").is_ok());

        // Multi-token or whitespace-containing SRI strings must be rejected.
        let sha_abc = format!("sha256-{}", base64_encode(&sha256(b"abc")));
        assert!(Checksum::parse_integrity(&format!("{sha_abc} {b3_abc}")).is_err());
        assert!(Checksum::parse_integrity(&format!("{sha_abc}?opt=1")).is_err());
    }

    #[test]
    fn integrity_errors() {
        assert!(Checksum::parse_integrity("").is_err());
        assert!(Checksum::parse_integrity("sha256").is_err());
        assert!(Checksum::parse_integrity("md5-AAAA").is_err());
        assert!(Checksum::parse_integrity("sha256-AAAA").is_err());
        assert!(Checksum::parse_integrity("sha256-!!!!").is_err());
    }

    #[test]
    fn hex_parse() {
        let h = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let c = str::parse::<Checksum>(h).unwrap();
        assert_eq!(c.algorithm, Algorithm::Sha256);
        assert!(c.matches(b"abc"));
        assert!(Checksum::sha256_hex(&h.to_uppercase()).is_ok());
        assert!(Checksum::sha256_hex("abcd").is_err());
        assert!(str::parse::<Checksum>("xyz").is_err());
        assert_eq!(
            str::parse::<Checksum>(&sha1_hex(b"a")).unwrap().algorithm,
            Algorithm::Sha1
        );
    }
}

/// Port of Bazel's `Fingerprint` (SHA-256 over protobuf-coded values), as used by
/// `DigestWriter.computePredeclaredInputHash` and `RepoRecordedInput.Dirents`.
#[derive(Default)]
pub struct Fingerprint {
    buf: Vec<u8>,
}

impl Fingerprint {
    pub fn new() -> Self {
        Self::default()
    }

    fn varint(&mut self, mut v: u64) {
        loop {
            if v < 0x80 {
                self.buf.push(v as u8);
                return;
            }
            self.buf.push((v & 0x7f) as u8 | 0x80);
            v >>= 7;
        }
    }

    /// `addInt`: `CodedOutputStream.writeInt32NoTag` (negative values are sign-extended to 64 bits).
    pub fn add_int(&mut self, x: i32) -> &mut Self {
        self.varint(x as i64 as u64);
        self
    }

    pub fn add_bytes(&mut self, b: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(b);
        self
    }

    pub fn add_boolean(&mut self, b: bool) -> &mut Self {
        self.buf.push(b as u8);
        self
    }

    /// `addString`: length-prefixed internal (Latin-1 / raw UTF-8) bytes.
    pub fn add_string(&mut self, s: &str) -> &mut Self {
        self.varint(s.len() as u64);
        self.buf.extend_from_slice(s.as_bytes());
        self
    }

    pub fn add_nullable_string(&mut self, s: Option<&str>) -> &mut Self {
        match s {
            None => self.add_boolean(false),
            Some(s) => {
                self.add_boolean(true);
                self.add_string(s)
            }
        }
    }

    pub fn add_strings<S: AsRef<str>>(&mut self, items: &[S]) -> &mut Self {
        self.add_int(items.len() as i32);
        for i in items {
            self.add_string(i.as_ref());
        }
        self
    }

    pub fn digest(&self) -> [u8; 32] {
        sha256(&self.buf)
    }

    pub fn hex_digest(&self) -> String {
        to_hex(&self.digest())
    }
}
