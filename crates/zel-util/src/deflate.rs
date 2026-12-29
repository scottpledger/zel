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

//! Pure-Rust DEFLATE (RFC 1951) / gzip (RFC 1952): an LZ77 hash-chain compressor emitting
//! fixed-Huffman blocks, and and `inflate` / `gunzip` decoding backed by `miniz_oxide`.

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// CRC-32 (IEEE 802.3) as used by gzip.
pub fn crc32(data: &[u8]) -> u32 {
    // Slicing-by-8: eight table lookups per 8 input bytes instead of one dependent lookup per byte.
    static TABLES: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    let t = TABLES.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for (i, e) in t[0].iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        for i in 0..256 {
            for k in 1..8 {
                let prev = t[k - 1][i];
                t[k][i] = t[0][(prev & 0xFF) as usize] ^ (prev >> 8);
            }
        }
        t
    });
    let mut c = 0xFFFF_FFFFu32;
    let (body, rest) = data.as_chunks::<8>();
    for ch in body {
        let lo = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) ^ c;
        let hi = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        c = t[7][(lo & 0xFF) as usize]
            ^ t[6][((lo >> 8) & 0xFF) as usize]
            ^ t[5][((lo >> 16) & 0xFF) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xFF) as usize]
            ^ t[2][((hi >> 8) & 0xFF) as usize]
            ^ t[1][((hi >> 16) & 0xFF) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in rest {
        c = t[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn bits(&mut self, v: u32, count: u32) {
        self.acc |= (v as u64) << self.n;
        self.n += count;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// Huffman codes are sent most-significant bit first.
    fn code(&mut self, code: u32, len: u32) {
        let mut rev = 0;
        for i in 0..len {
            if code & (1 << i) != 0 {
                rev |= 1 << (len - 1 - i);
            }
        }
        self.bits(rev, len);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

fn write_lit(w: &mut BitWriter, sym: u32) {
    match sym {
        0..=143 => w.code(0x30 + sym, 8),
        144..=255 => w.code(0x190 + sym - 144, 9),
        256..=279 => w.code(sym - 256, 7),
        _ => w.code(0xC0 + sym - 280, 8),
    }
}

/// Raw DEFLATE stream using LZ77 + fixed Huffman coding.
pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter {
        out: Vec::with_capacity(data.len() / 3 + 16),
        acc: 0,
        n: 0,
    };
    w.bits(1, 1); // BFINAL
    w.bits(1, 2); // fixed Huffman
    const HBITS: usize = 15;
    let mut head = vec![usize::MAX; 1 << HBITS];
    let mut prev = vec![usize::MAX; data.len()];
    let hash = |i: usize| -> usize {
        let v = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | (data[i + 2] as u32);
        (v.wrapping_mul(0x9E37_79B1) >> (32 - HBITS as u32)) as usize
    };
    let mut i = 0;
    while i < data.len() {
        let mut best_len = 0;
        let mut best_dist = 0;
        if i + 3 <= data.len() {
            let h = hash(i);
            let mut cand = head[h];
            let mut chain = 64;
            while cand != usize::MAX && chain > 0 && i - cand <= 32768 {
                let max = (data.len() - i).min(258);
                let mut l = 0;
                while l < max && data[cand + l] == data[i + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best_dist = i - cand;
                    if l == max {
                        break;
                    }
                }
                cand = prev[cand];
                chain -= 1;
            }
            prev[i] = head[h];
            head[h] = i;
        }
        if best_len >= 3 {
            let li = LEN_BASE
                .iter()
                .rposition(|&b| b as usize <= best_len)
                .unwrap();
            write_lit(&mut w, 257 + li as u32);
            w.bits(
                (best_len - LEN_BASE[li] as usize) as u32,
                LEN_EXTRA[li] as u32,
            );
            let di = DIST_BASE
                .iter()
                .rposition(|&b| b as usize <= best_dist)
                .unwrap();
            w.code(di as u32, 5);
            w.bits(
                (best_dist - DIST_BASE[di] as usize) as u32,
                DIST_EXTRA[di] as u32,
            );
            // Insert skipped positions into the hash chains.
            for k in 1..best_len {
                let p = i + k;
                if p + 3 <= data.len() {
                    let h = hash(p);
                    prev[p] = head[h];
                    head[h] = p;
                }
            }
            i += best_len;
        } else {
            write_lit(&mut w, data[i] as u32);
            i += 1;
        }
    }
    write_lit(&mut w, 256);
    w.finish()
}

/// gzip container around [`deflate`] (what `java.util.zip.GZIPOutputStream` produces).
pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    out.extend(deflate(data));
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// gzip container around a `miniz_oxide` level-1 deflate stream. About 20x faster than
/// [`gzip`] on large inputs; for callers that do not need that function's exact output bytes.
pub fn gzip_fast(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    out.extend(miniz_oxide::deflate::compress_to_vec(data, 1));
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// Inflates a raw DEFLATE stream; returns the data and the number of input bytes consumed.
pub fn inflate(data: &[u8]) -> Result<(Vec<u8>, usize), String> {
    use miniz_oxide::inflate::core::{decompress, inflate_flags, DecompressorOxide};
    use miniz_oxide::inflate::TINFLStatus;
    let mut state = DecompressorOxide::new();
    let mut out = vec![0u8; data.len().saturating_mul(4).max(4096)];
    let (mut in_pos, mut out_pos) = (0usize, 0usize);
    loop {
        // No `HAS_MORE_INPUT`: `data` is the whole stream. The output buffer doubles as the
        // history window, so it must never wrap.
        let (status, consumed, written) = decompress(
            &mut state,
            &data[in_pos..],
            &mut out,
            out_pos,
            inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        in_pos += consumed;
        out_pos += written;
        match status {
            TINFLStatus::Done => {
                out.truncate(out_pos);
                return Ok((out, in_pos));
            }
            TINFLStatus::HasMoreOutput => {
                let grown = out.len().saturating_mul(2);
                out.resize(grown, 0);
            }
            TINFLStatus::FailedCannotMakeProgress | TINFLStatus::NeedsMoreInput => {
                return Err("truncated deflate stream".into())
            }
            other => return Err(format!("invalid deflate stream: {other:?}")),
        }
    }
}

/// Decompresses a gzip stream (single member), verifying CRC and length.
pub fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[0] != 0x1f || data[1] != 0x8b || data[2] != 8 {
        return Err("not in GZIP format".into());
    }
    let flags = data[3];
    let mut p = 10;
    if flags & 4 != 0 {
        let xlen = u16::from_le_bytes([data[p], data[p + 1]]) as usize;
        p += 2 + xlen;
    }
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            while *data.get(p).ok_or("truncated gzip header")? != 0 {
                p += 1;
            }
            p += 1;
        }
    }
    if flags & 2 != 0 {
        p += 2;
    }
    let (out, used) = inflate(data.get(p..).ok_or("truncated gzip")?)?;
    let t = p + used;
    if data.len() < t + 8 {
        return Err("truncated gzip trailer".into());
    }
    let crc = u32::from_le_bytes(data[t..t + 4].try_into().unwrap());
    let isize = u32::from_le_bytes(data[t + 4..t + 8].try_into().unwrap());
    if crc != crc32(&out) || isize != out.len() as u32 {
        return Err("gzip CRC/length mismatch".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn roundtrip_various() {
        let mut big = Vec::new();
        for i in 0..5000 {
            big.extend_from_slice(
                format!(
                    "{{\"name\":\"event {}\",\"ph\":\"X\",\"ts\":{}}},\n",
                    i % 37,
                    i * 13
                )
                .as_bytes(),
            );
        }
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            b"a".to_vec(),
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
            (0..=255u8).collect(),
            big.clone(),
        ];
        for c in cases {
            let z = gzip(&c);
            assert_eq!(gunzip(&z).unwrap(), c);
        }
        let z = gzip(&big);
        assert!(
            z.len() * 4 < big.len(),
            "poor ratio {} -> {}",
            big.len(),
            z.len()
        );
    }

    #[test]
    fn inflates_stored_block() {
        // Stored block: "hello"
        let stored = [1u8, 5, 0, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate(&stored).unwrap().0, b"hello");
    }

    #[test]
    fn inflate_reports_consumed_bytes_and_ignores_trailing_data() {
        let stored = [1u8, 5, 0, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o', 9, 9, 9];
        let (out, used) = inflate(&stored).unwrap();
        assert_eq!(out, b"hello");
        assert_eq!(used, 10);
    }

    #[test]
    fn inflate_grows_output_for_highly_compressible_input() {
        let big = vec![b'z'; 8 << 20];
        let raw = deflate(&big);
        assert!(raw.len() * 100 < big.len());
        assert_eq!(inflate(&raw).unwrap(), (big, raw.len()));
    }

    #[test]
    fn inflate_rejects_truncated_and_invalid_streams() {
        let raw = deflate(&b"hello hello hello hello hello".repeat(50));
        assert!(inflate(&raw[..raw.len() - 2]).is_err());
        assert!(inflate(&[]).is_err());
        // BTYPE 3 is reserved.
        assert!(inflate(&[0b0000_0111]).is_err());
        // A stored block whose LEN/NLEN do not match.
        assert!(inflate(&[1, 5, 0, 0, 0, b'h', b'e', b'l', b'l', b'o']).is_err());
    }

    #[test]
    fn gunzip_rejects_crc_mismatch_and_bad_header() {
        let mut z = gzip(b"payload payload payload");
        let n = z.len();
        z[n - 8] ^= 1;
        assert!(gunzip(&z).is_err());
        assert!(gunzip(b"not gzip at all, not gzip at all").is_err());
    }

    #[test]
    fn interoperates_with_system_gzip_when_available() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let data: Vec<u8> = (0..20000)
            .map(|i| (i * 7 % 251) as u8)
            .chain(b"hello hello hello".iter().copied())
            .collect();
        // Our output must be readable by gzip -d.
        let Ok(mut child) = Command::new("gzip")
            .arg("-dc")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            return;
        };
        let z = gzip(&data);
        child.stdin.take().unwrap().write_all(&z).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.stdout, data);
        // And we must read gzip -9's dynamic-Huffman output.
        let Ok(mut c2) = Command::new("gzip")
            .arg("-9c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            return;
        };
        let mut stdin = c2.stdin.take().unwrap();
        let d2 = data.clone();
        let t = std::thread::spawn(move || {
            stdin.write_all(&d2).unwrap();
        });
        let out = c2.wait_with_output().unwrap();
        t.join().unwrap();
        assert_eq!(gunzip(&out.stdout).unwrap(), data);
    }
}

#[cfg(test)]
mod fast_tests {
    use super::*;

    #[test]
    fn crc32_matches_known_values_and_bytewise() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let data: Vec<u8> = (0..10_007u32).map(|i| (i * 31 + 7) as u8).collect();
        for n in [0, 1, 7, 8, 9, 63, 64, 1000, data.len()] {
            let mut c = 0xFFFF_FFFFu32;
            for &b in &data[..n] {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xEDB8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            assert_eq!(crc32(&data[..n]), c ^ 0xFFFF_FFFF, "n={n}");
        }
    }

    #[test]
    fn gzip_fast_roundtrips() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(gunzip(&gzip_fast(&data)).unwrap(), data);
        assert_eq!(gunzip(&gzip_fast(b"")).unwrap(), b"");
    }
}
