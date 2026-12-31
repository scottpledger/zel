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

//! Pure-Rust Zstandard (RFC 8878) compressor and decompressor with xxHash-64 content checksums.

/// Errors from decoding a zstd stream. `Display` text is stable and shown to users.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ZstdError {
    #[error("Zstd bitstream end mark missing")]
    BitstreamEndMarkMissing,
    #[error("Zstd FSE table is corrupt")]
    FSETableIsCorrupt,
    #[error("Zstd FSE accuracy log too large")]
    FSEAccuracyLogTooLarge,
    #[error("Zstd FSE table truncated")]
    FSETableTruncated,
    #[error("Zstd Huffman weights invalid")]
    HuffmanWeightsInvalid,
    #[error("Zstd Huffman weight too large")]
    HuffmanWeightTooLarge,
    #[error("Zstd Huffman max bits too large")]
    HuffmanMaxBitsTooLarge,
    #[error("Zstd Huffman weights do not sum to a power of two")]
    HuffmanWeightsDoNotSumToAPowerOfTwo,
    #[error("Zstd Huffman table is corrupt")]
    HuffmanTableIsCorrupt,
    #[error("Zstd Huffman stream is corrupt")]
    HuffmanStreamIsCorrupt,
    #[error("Zstd Huffman header truncated")]
    HuffmanHeaderTruncated,
    #[error("Zstd Huffman header invalid")]
    HuffmanHeaderInvalid,
    #[error("Zstd Huffman weights overflow")]
    HuffmanWeightsOverflow,
    #[error("Zstd literals section truncated")]
    LiteralsSectionTruncated,
    #[error("Zstd literals header truncated")]
    LiteralsHeaderTruncated,
    #[error("Zstd literals too large")]
    LiteralsTooLarge,
    #[error("Zstd raw literals truncated")]
    RawLiteralsTruncated,
    #[error("Zstd RLE literals truncated")]
    RLELiteralsTruncated,
    #[error("Zstd compressed literals truncated")]
    CompressedLiteralsTruncated,
    #[error("Zstd literal jump table truncated")]
    LiteralJumpTableTruncated,
    #[error("Zstd literal stream sizes invalid")]
    LiteralStreamSizesInvalid,
    #[error("Zstd RLE sequence symbol out of range")]
    RLESequenceSymbolOutOfRange,
    #[error("Zstd sequences section truncated")]
    SequencesSectionTruncated,
    #[error("Zstd sequences header truncated")]
    SequencesHeaderTruncated,
    #[error("Zstd block has trailing data")]
    BlockHasTrailingData,
    #[error("Zstd reserved sequence mode bits set")]
    ReservedSequenceModeBitsSet,
    #[error("Zstd sequence symbol out of range")]
    SequenceSymbolOutOfRange,
    #[error("Zstd sequence bitstream overrun")]
    SequenceBitstreamOverrun,
    #[error("Zstd invalid repeat offset")]
    InvalidRepeatOffset,
    #[error("Zstd sequence literal length exceeds literals")]
    SequenceLiteralLengthExceedsLiterals,
    #[error("Zstd block output exceeds block size limit")]
    BlockOutputExceedsBlockSizeLimit,
    #[error("Zstd sequence bitstream not fully consumed")]
    SequenceBitstreamNotFullyConsumed,
    #[error("Zstd skippable frame truncated")]
    SkippableFrameTruncated,
    #[error("Zstd frame header has reserved bit set")]
    FrameHeaderHasReservedBitSet,
    #[error("Zstd frame header truncated")]
    FrameHeaderTruncated,
    #[error("Truncated block data")]
    TruncatedBlockData,
    #[error("Zstd reserved block type")]
    ReservedBlockType,
    #[error("Zstd frame content size mismatch")]
    FrameContentSizeMismatch,
    #[error("Zstd content checksum truncated")]
    ContentChecksumTruncated,
    #[error("Zstd content checksum mismatch")]
    ContentChecksumMismatch,
    #[error("Zstd bitstream is empty")]
    BitstreamIsEmpty,
    #[error("Zstd treeless literals without previous Huffman table")]
    TreelessLiteralsWithoutPreviousHuffmanTable,
    #[error("Zstd sequence table truncated")]
    SequenceTableTruncated,
    #[error("Zstd repeat sequence table without previous table")]
    RepeatSequenceTableWithoutPreviousTable,
    #[error("Not a zstd archive (bad magic number)")]
    NotAZstdArchiveBadMagicNumber,
    #[error("Zstd: unknown frame magic")]
    UnknownFrameMagic,
    #[error("Invalid zstd match offset: {offset} (out len is {out_len})")]
    InvalidMatchOffset { offset: u64, out_len: u64 },
    #[error("Zstd frame requires dictionary {dict_id}, which is not supported")]
    DictionaryRequired { dict_id: u32 },
}

impl From<ZstdError> for String {
    fn from(e: ZstdError) -> Self {
        e.to_string()
    }
}

const MAGIC: u32 = 0xFD2F_B528;
const BLOCK_MAX: usize = 128 * 1024;

#[inline(always)]
fn mask(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

/// Backward bitstream (read from the last byte towards the first, MSB first).
struct Rev<'a> {
    d: &'a [u8],
    /// Remaining valid bits; becomes negative when the stream was over-read.
    pos: i64,
}

impl<'a> Rev<'a> {
    fn new(d: &'a [u8]) -> Result<Self, ZstdError> {
        let last = *d.last().ok_or(ZstdError::BitstreamIsEmpty)?;
        if last == 0 {
            return Err(ZstdError::BitstreamEndMarkMissing);
        }
        let h = 7 - last.leading_zeros() as i64;
        Ok(Self {
            d,
            pos: (d.len() as i64 - 1) * 8 + h,
        })
    }

    #[inline(always)]
    fn load(&self, idx: usize) -> u64 {
        if idx + 8 <= self.d.len() {
            u64::from_le_bytes(self.d[idx..idx + 8].try_into().unwrap())
        } else {
            let mut b = [0u8; 8];
            if idx < self.d.len() {
                let n = self.d.len() - idx;
                b[..n].copy_from_slice(&self.d[idx..]);
            }
            u64::from_le_bytes(b)
        }
    }

    /// Peeks `n` (<= 32) bits; bits below the start of the stream read as zero.
    #[inline(always)]
    fn peek(&self, n: u32) -> u64 {
        if n == 0 {
            return 0;
        }
        let start = self.pos - n as i64;
        if start >= 0 {
            (self.load((start >> 3) as usize) >> (start & 7)) & mask(n)
        } else if self.pos <= 0 {
            0
        } else {
            (self.load(0) & mask(self.pos as u32)) << (-start)
        }
    }

    #[inline(always)]
    fn read(&mut self, n: u32) -> u64 {
        let v = self.peek(n);
        self.pos -= n as i64;
        v
    }
}

/// Forward bit writer paired with [`Rev`].
#[derive(Default)]
struct FwdBits {
    out: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl FwdBits {
    #[inline(always)]
    fn push(&mut self, val: u64, n: u32) {
        if n == 0 {
            return;
        }
        debug_assert!(n <= 32);
        self.acc |= (val & mask(n)) << self.bits;
        self.bits += n;
        while self.bits >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish_with_sentinel(mut self) -> Vec<u8> {
        self.push(1, 1);
        if self.bits > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

// ---------------------------------------------------------------------------
// FSE
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Fse {
    al: u32,
    sym: Vec<u8>,
    nb: Vec<u8>,
    base: Vec<u16>,
}

impl Fse {
    fn rle(symbol: u8) -> Self {
        Fse {
            al: 0,
            sym: vec![symbol],
            nb: vec![0],
            base: vec![0],
        }
    }

    fn build(norm: &[i16], al: u32) -> Result<Self, ZstdError> {
        let size = 1usize << al;
        let mut sym = vec![0u8; size];
        let mut next = vec![0u32; norm.len()];
        let mut high = size as isize - 1;
        for (s, &c) in norm.iter().enumerate() {
            if c == -1 {
                sym[high as usize] = s as u8;
                high -= 1;
                next[s] = 1;
            } else {
                next[s] = c as u32;
            }
        }
        let step = (size >> 1) + (size >> 3) + 3;
        let m = size - 1;
        let mut pos = 0usize;
        for (s, &c) in norm.iter().enumerate() {
            for _ in 0..c.max(0) {
                sym[pos] = s as u8;
                pos = (pos + step) & m;
                while pos as isize > high {
                    pos = (pos + step) & m;
                }
            }
        }
        if pos != 0 {
            return Err(ZstdError::FSETableIsCorrupt);
        }
        let mut nb = vec![0u8; size];
        let mut base = vec![0u16; size];
        for u in 0..size {
            let s = sym[u] as usize;
            let n = next[s];
            next[s] += 1;
            let bits = al - (31 - n.leading_zeros());
            nb[u] = bits as u8;
            base[u] = ((n << bits) as usize - size) as u16;
        }
        Ok(Fse { al, sym, nb, base })
    }

    /// Finds any state encoding `symbol` (used for the final sequence in a block).
    fn initial_state(&self, symbol: u8) -> usize {
        self.sym
            .iter()
            .position(|&s| s == symbol)
            .expect("symbol present in predefined FSE table")
    }

    /// Finds `(prev_state, low_bits, nbits)` transitioning to `target_state` while emitting `symbol`.
    fn encode_step(&self, target_state: usize, symbol: u8) -> (usize, u64, u32) {
        for prev in 0..self.sym.len() {
            if self.sym[prev] == symbol {
                let nb = self.nb[prev] as u32;
                let lo = self.base[prev] as usize;
                let span = 1usize << nb;
                if target_state >= lo && target_state < lo + span {
                    return (prev, (target_state - lo) as u64, nb);
                }
            }
        }
        unreachable!("predefined FSE table covers all target states for every valid symbol")
    }
}

/// Reads an FSE table description. Returns (table, bytes consumed).
fn fse_read_table(data: &[u8], max_sv: usize, max_al: u32) -> Result<(Fse, usize), ZstdError> {
    let mut bitpos = 0usize;
    let get = |bitpos: usize, n: u32| -> u32 {
        let idx = bitpos >> 3;
        let mut b = [0u8; 8];
        if idx < data.len() {
            let k = (data.len() - idx).min(8);
            b[..k].copy_from_slice(&data[idx..idx + k]);
        }
        ((u64::from_le_bytes(b) >> (bitpos & 7)) & mask(n)) as u32
    };
    let al = get(bitpos, 4) + 5;
    bitpos += 4;
    if al > max_al {
        return Err(ZstdError::FSEAccuracyLogTooLarge);
    }
    let mut remaining: i32 = (1 << al) + 1;
    let mut threshold: i32 = 1 << al;
    let mut nbits = al + 1;
    let mut norm: Vec<i16> = Vec::new();
    let mut prev0 = false;
    while remaining > 1 && norm.len() <= max_sv {
        if prev0 {
            let mut n0 = norm.len();
            loop {
                let r = get(bitpos, 2);
                bitpos += 2;
                n0 += r as usize;
                if r != 3 {
                    break;
                }
                if n0 > max_sv + 1 {
                    return Err(ZstdError::FSETableIsCorrupt);
                }
            }
            if n0 > max_sv + 1 {
                return Err(ZstdError::FSETableIsCorrupt);
            }
            while norm.len() < n0 {
                norm.push(0);
            }
            if norm.len() > max_sv {
                break;
            }
        }
        let max = (2 * threshold - 1) - remaining;
        let low = get(bitpos, nbits - 1) as i32;
        let mut count;
        if low < max {
            count = low;
            bitpos += (nbits - 1) as usize;
        } else {
            count = get(bitpos, nbits) as i32 & (2 * threshold - 1);
            if count >= threshold {
                count -= max;
            }
            bitpos += nbits as usize;
        }
        count -= 1;
        remaining -= count.abs();
        norm.push(count as i16);
        prev0 = count == 0;
        while remaining < threshold {
            nbits -= 1;
            threshold >>= 1;
        }
    }
    if remaining != 1 {
        return Err(ZstdError::FSETableIsCorrupt);
    }
    let used = bitpos.div_ceil(8);
    if used > data.len() {
        return Err(ZstdError::FSETableTruncated);
    }
    Ok((Fse::build(&norm, al)?, used))
}

fn predefined_ll() -> Fse {
    const N: [i16; 36] = [
        4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1,
        1, 1, -1, -1, -1, -1,
    ];
    Fse::build(&N, 6).unwrap()
}
fn predefined_ml() -> Fse {
    const N: [i16; 53] = [
        1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
    ];
    Fse::build(&N, 6).unwrap()
}
fn predefined_of() -> Fse {
    const N: [i16; 29] = [
        1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
    ];
    Fse::build(&N, 5).unwrap()
}

const LL_BASE: [u32; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 32, 40, 48, 64,
    128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];
const LL_BITS: [u8; 36] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11,
    12, 13, 14, 15, 16,
];
const ML_BASE: [u32; 53] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027,
    2051, 4099, 8195, 16387, 32771, 65539,
];
const ML_BITS: [u8; 53] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
];

// ---------------------------------------------------------------------------
// Huffman
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Huf {
    max_bits: u32,
    /// entry = symbol | (nbits << 8)
    table: Vec<u16>,
}

impl Huf {
    fn from_weights(weights: &[u8]) -> Result<Self, ZstdError> {
        if weights.is_empty() || weights.len() > 255 {
            return Err(ZstdError::HuffmanWeightsInvalid);
        }
        let mut total: u32 = 0;
        for &w in weights {
            if w > 11 {
                return Err(ZstdError::HuffmanWeightTooLarge);
            }
            if w > 0 {
                total += 1 << (w - 1);
            }
        }
        if total == 0 {
            return Err(ZstdError::HuffmanWeightsInvalid);
        }
        let max_bits = 32 - total.leading_zeros();
        if max_bits > 11 {
            return Err(ZstdError::HuffmanMaxBitsTooLarge);
        }
        let rest = (1u32 << max_bits) - total;
        if !rest.is_power_of_two() {
            return Err(ZstdError::HuffmanWeightsDoNotSumToAPowerOfTwo);
        }
        let last = (rest.trailing_zeros() + 1) as u8;
        let mut w: Vec<u8> = weights.to_vec();
        w.push(last);

        let size = 1usize << max_bits;
        let mut table = vec![0u16; size];
        let mut pos = 0usize;
        for weight in 1..=max_bits as u8 {
            let run = 1usize << (weight - 1);
            let nb = max_bits + 1 - weight as u32;
            for (s, &sw) in w.iter().enumerate() {
                if sw == weight {
                    for e in &mut table[pos..pos + run] {
                        *e = s as u16 | ((nb as u16) << 8);
                    }
                    pos += run;
                }
            }
        }
        if pos != size {
            return Err(ZstdError::HuffmanTableIsCorrupt);
        }
        Ok(Huf { max_bits, table })
    }

    fn decode_stream(&self, data: &[u8], count: usize, out: &mut Vec<u8>) -> Result<(), ZstdError> {
        let mut r = Rev::new(data)?;
        out.reserve(count);
        for _ in 0..count {
            let e = self.table[r.peek(self.max_bits) as usize];
            r.pos -= (e >> 8) as i64;
            out.push(e as u8);
        }
        if r.pos != 0 {
            return Err(ZstdError::HuffmanStreamIsCorrupt);
        }
        Ok(())
    }
}

/// Reads a Huffman tree description. Returns (table, bytes consumed).
fn read_huf_tree(data: &[u8]) -> Result<(Huf, usize), ZstdError> {
    let hb = *data.first().ok_or(ZstdError::HuffmanHeaderTruncated)? as usize;
    let mut weights: Vec<u8> = Vec::new();

    let used = if hb >= 128 {
        let n = hb - 127;
        let nbytes = n.div_ceil(2);
        if data.len() < 1 + nbytes {
            return Err(ZstdError::HuffmanHeaderTruncated);
        }
        for i in 0..n {
            let b = data[1 + i / 2];
            weights.push(if i % 2 == 0 { b >> 4 } else { b & 15 });
        }
        1 + nbytes
    } else {
        if hb == 0 || data.len() < 1 + hb {
            return Err(ZstdError::HuffmanHeaderInvalid);
        }
        let comp = &data[1..1 + hb];
        let (fse, tlen) = fse_read_table(comp, 255, 6)?;
        let mut r = Rev::new(&comp[tlen..])?;
        let mut s1 = r.read(fse.al) as usize;
        let mut s2 = r.read(fse.al) as usize;
        loop {
            if weights.len() > 255 {
                return Err(ZstdError::HuffmanWeightsOverflow);
            }
            weights.push(fse.sym[s1]);
            s1 = fse.base[s1] as usize + r.read(fse.nb[s1] as u32) as usize;
            if r.pos < 0 {
                weights.push(fse.sym[s2]);
                break;
            }
            weights.push(fse.sym[s2]);
            s2 = fse.base[s2] as usize + r.read(fse.nb[s2] as u32) as usize;
            if r.pos < 0 {
                weights.push(fse.sym[s1]);
                break;
            }
        }
        if weights.len() > 255 {
            return Err(ZstdError::HuffmanWeightsOverflow);
        }
        1 + hb
    };
    Ok((Huf::from_weights(&weights)?, used))
}

// ---------------------------------------------------------------------------
// Frame decoding
// ---------------------------------------------------------------------------

struct FrameState {
    huf: Option<Huf>,
    ll: Option<Fse>,
    of: Option<Fse>,
    ml: Option<Fse>,
    reps: [usize; 3],
}

fn decode_literals(
    blk: &[u8],
    st: &mut FrameState,
    lits: &mut Vec<u8>,
) -> Result<usize, ZstdError> {
    lits.clear();
    if blk.is_empty() {
        return Err(ZstdError::LiteralsSectionTruncated);
    }
    let b0 = blk[0];
    let ltype = b0 & 3;
    let sf = (b0 >> 2) & 3;
    match ltype {
        0 | 1 => {
            let (size, hdr) = match sf {
                0 | 2 => ((b0 >> 3) as usize, 1),
                1 => {
                    if blk.len() < 2 {
                        return Err(ZstdError::LiteralsHeaderTruncated);
                    }
                    (((b0 >> 4) as usize) | ((blk[1] as usize) << 4), 2)
                }
                _ => {
                    if blk.len() < 3 {
                        return Err(ZstdError::LiteralsHeaderTruncated);
                    }
                    (
                        ((b0 >> 4) as usize) | ((blk[1] as usize) << 4) | ((blk[2] as usize) << 12),
                        3,
                    )
                }
            };
            if size > BLOCK_MAX {
                return Err(ZstdError::LiteralsTooLarge);
            }
            if ltype == 0 {
                if blk.len() < hdr + size {
                    return Err(ZstdError::RawLiteralsTruncated);
                }
                lits.extend_from_slice(&blk[hdr..hdr + size]);
                Ok(hdr + size)
            } else {
                if blk.len() < hdr + 1 {
                    return Err(ZstdError::RLELiteralsTruncated);
                }
                lits.resize(size, blk[hdr]);
                Ok(hdr + 1)
            }
        }
        _ => {
            let (hdr, streams, bits) = match sf {
                0 => (3usize, 1usize, 10u32),
                1 => (3, 4, 10),
                2 => (4, 4, 14),
                _ => (5, 4, 18),
            };
            if blk.len() < hdr {
                return Err(ZstdError::LiteralsHeaderTruncated);
            }
            let mut v = 0u64;
            for (i, &b) in blk.iter().enumerate().take(hdr) {
                v |= (b as u64) << (8 * i);
            }
            v >>= 4;
            let regen = (v & mask(bits)) as usize;
            let comp = ((v >> bits) & mask(bits)) as usize;
            if regen > BLOCK_MAX {
                return Err(ZstdError::LiteralsTooLarge);
            }
            if blk.len() < hdr + comp {
                return Err(ZstdError::CompressedLiteralsTruncated);
            }
            let body = &blk[hdr..hdr + comp];
            let mut off = 0usize;
            if ltype == 2 {
                let (h, used) = read_huf_tree(body)?;
                st.huf = Some(h);
                off = used;
            }
            let huf = st
                .huf
                .as_ref()
                .ok_or(ZstdError::TreelessLiteralsWithoutPreviousHuffmanTable)?;
            let data = &body[off..];
            if streams == 1 {
                huf.decode_stream(data, regen, lits)?;
            } else {
                if data.len() < 6 {
                    return Err(ZstdError::LiteralJumpTableTruncated);
                }
                let s1 = u16::from_le_bytes([data[0], data[1]]) as usize;
                let s2 = u16::from_le_bytes([data[2], data[3]]) as usize;
                let s3 = u16::from_le_bytes([data[4], data[5]]) as usize;
                let rest = &data[6..];
                if s1 + s2 + s3 > rest.len() {
                    return Err(ZstdError::LiteralStreamSizesInvalid);
                }
                let seg = regen.div_ceil(4);
                if seg * 3 > regen {
                    return Err(ZstdError::LiteralStreamSizesInvalid);
                }
                huf.decode_stream(&rest[..s1], seg, lits)?;
                huf.decode_stream(&rest[s1..s1 + s2], seg, lits)?;
                huf.decode_stream(&rest[s1 + s2..s1 + s2 + s3], seg, lits)?;
                huf.decode_stream(&rest[s1 + s2 + s3..], regen - 3 * seg, lits)?;
            }
            Ok(hdr + comp)
        }
    }
}

fn read_seq_table(
    mode: u8,
    blk: &[u8],
    pos: &mut usize,
    prev: &Option<Fse>,
    predefined: fn() -> Fse,
    max_sv: usize,
    max_al: u32,
) -> Result<Fse, ZstdError> {
    match mode {
        0 => Ok(predefined()),
        1 => {
            let b = *blk.get(*pos).ok_or(ZstdError::SequenceTableTruncated)?;
            *pos += 1;
            if b as usize > max_sv {
                return Err(ZstdError::RLESequenceSymbolOutOfRange);
            }
            Ok(Fse::rle(b))
        }
        2 => {
            let (t, used) = fse_read_table(&blk[(*pos).min(blk.len())..], max_sv, max_al)?;
            *pos += used;
            Ok(t)
        }
        _ => prev
            .clone()
            .ok_or(ZstdError::RepeatSequenceTableWithoutPreviousTable),
    }
}

fn decode_block(
    blk: &[u8],
    st: &mut FrameState,
    lits: &mut Vec<u8>,
    out: &mut Vec<u8>,
    frame_start: usize,
    window: u64,
) -> Result<(), ZstdError> {
    let block_out_start = out.len();
    let mut pos = decode_literals(blk, st, lits)?;
    if pos >= blk.len() {
        return Err(ZstdError::SequencesSectionTruncated);
    }
    let b0 = blk[pos] as usize;
    pos += 1;
    let nseq = if b0 == 0 {
        0
    } else if b0 < 128 {
        b0
    } else if b0 < 255 {
        if pos >= blk.len() {
            return Err(ZstdError::SequencesHeaderTruncated);
        }
        let v = ((b0 - 128) << 8) + blk[pos] as usize;
        pos += 1;
        v
    } else {
        if pos + 2 > blk.len() {
            return Err(ZstdError::SequencesHeaderTruncated);
        }
        let v = blk[pos] as usize + ((blk[pos + 1] as usize) << 8) + 0x7F00;
        pos += 2;
        v
    };
    if nseq == 0 {
        if pos != blk.len() {
            return Err(ZstdError::BlockHasTrailingData);
        }
        out.extend_from_slice(lits);
        return Ok(());
    }
    if pos >= blk.len() {
        return Err(ZstdError::SequencesHeaderTruncated);
    }
    let modes = blk[pos];
    pos += 1;
    if modes & 3 != 0 {
        return Err(ZstdError::ReservedSequenceModeBitsSet);
    }
    let ll = read_seq_table(modes >> 6, blk, &mut pos, &st.ll, predefined_ll, 35, 9)?;
    let of = read_seq_table(
        (modes >> 4) & 3,
        blk,
        &mut pos,
        &st.of,
        predefined_of,
        31,
        8,
    )?;
    let ml = read_seq_table(
        (modes >> 2) & 3,
        blk,
        &mut pos,
        &st.ml,
        predefined_ml,
        52,
        9,
    )?;
    if ll.sym.iter().any(|&s| s as usize >= LL_BASE.len())
        || ml.sym.iter().any(|&s| s as usize >= ML_BASE.len())
        || of.sym.iter().any(|&s| s > 31)
    {
        return Err(ZstdError::SequenceSymbolOutOfRange);
    }
    let mut r = Rev::new(&blk[pos..])?;
    let mut s_ll = r.read(ll.al) as usize;
    let mut s_of = r.read(of.al) as usize;
    let mut s_ml = r.read(ml.al) as usize;

    let mut lit_pos = 0usize;
    let mut reps = st.reps;
    let out_limit = block_out_start + BLOCK_MAX;
    let avail_total = |out: &Vec<u8>| (out.len() - frame_start) as u64;

    for i in 0..nseq {
        let llc = ll.sym[s_ll] as usize;
        let mlc = ml.sym[s_ml] as usize;
        let ofc = of.sym[s_of] as u32;
        let off_val = (1u64 << ofc) + r.read(ofc);
        let mlen = ML_BASE[mlc] as usize + r.read(ML_BITS[mlc] as u32) as usize;
        let llen = LL_BASE[llc] as usize + r.read(LL_BITS[llc] as u32) as usize;
        if i + 1 < nseq {
            s_ll = ll.base[s_ll] as usize + r.read(ll.nb[s_ll] as u32) as usize;
            s_ml = ml.base[s_ml] as usize + r.read(ml.nb[s_ml] as u32) as usize;
            s_of = of.base[s_of] as usize + r.read(of.nb[s_of] as u32) as usize;
        }
        if r.pos < 0 {
            return Err(ZstdError::SequenceBitstreamOverrun);
        }

        let offset: u64;
        if off_val > 3 {
            offset = off_val - 3;
            reps = [offset as usize, reps[0], reps[1]];
        } else {
            let idx = off_val as usize + if llen == 0 { 1 } else { 0 };
            match idx {
                1 => offset = reps[0] as u64,
                2 => {
                    offset = reps[1] as u64;
                    reps = [reps[1], reps[0], reps[2]];
                }
                3 => {
                    offset = reps[2] as u64;
                    reps = [reps[2], reps[0], reps[1]];
                }
                _ => {
                    let o = reps[0] as i64 - 1;
                    if o <= 0 {
                        return Err(ZstdError::InvalidRepeatOffset);
                    }
                    offset = o as u64;
                    reps = [offset as usize, reps[0], reps[1]];
                }
            }
        }

        if llen > lits.len() - lit_pos {
            return Err(ZstdError::SequenceLiteralLengthExceedsLiterals);
        }
        if out.len() + llen + mlen > out_limit {
            return Err(ZstdError::BlockOutputExceedsBlockSizeLimit);
        }
        out.extend_from_slice(&lits[lit_pos..lit_pos + llen]);
        lit_pos += llen;

        if offset == 0 || offset > avail_total(out) || offset > window {
            return Err(ZstdError::InvalidMatchOffset {
                offset,
                out_len: avail_total(out),
            });
        }
        let offset = offset as usize;
        let cur = out.len();
        if offset >= mlen {
            out.extend_from_within(cur - offset..cur - offset + mlen);
        } else {
            out.reserve(mlen);
            for k in 0..mlen {
                let b = out[cur - offset + k];
                out.push(b);
            }
        }
    }
    if r.pos != 0 {
        return Err(ZstdError::SequenceBitstreamNotFullyConsumed);
    }
    if out.len() + (lits.len() - lit_pos) > out_limit {
        return Err(ZstdError::BlockOutputExceedsBlockSizeLimit);
    }
    out.extend_from_slice(&lits[lit_pos..]);
    st.reps = reps;
    st.ll = Some(ll);
    st.of = Some(of);
    st.ml = Some(ml);
    Ok(())
}

/// Decompresses one or more concatenated RFC 8878 Zstandard frames.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, ZstdError> {
    let mut out = Vec::new();
    decompress_into(input, &mut out)?;
    Ok(out)
}

/// Decompresses into `out`, leaving any decoded prefix intact if a later block fails.
pub fn decompress_into(input: &[u8], out: &mut Vec<u8>) -> Result<(), ZstdError> {
    let mut pos = 0usize;
    let mut lits: Vec<u8> = Vec::new();
    let mut frames = 0usize;

    while pos < input.len() {
        if input.len() - pos < 4 {
            return Err(if frames > 0 {
                ZstdError::NotAZstdArchiveBadMagicNumber
            } else {
                ZstdError::FrameHeaderTruncated
            });
        }
        let magic = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
        if magic & 0xFFFF_FFF0 == 0x184D_2A50 {
            if input.len() - pos < 8 {
                return Err(ZstdError::SkippableFrameTruncated);
            }
            let n = u32::from_le_bytes(input[pos + 4..pos + 8].try_into().unwrap()) as usize;
            if input.len() - pos - 8 < n {
                return Err(ZstdError::SkippableFrameTruncated);
            }
            pos += 8 + n;
            frames += 1;
            continue;
        }
        if magic != MAGIC {
            return Err(if frames == 0 {
                ZstdError::NotAZstdArchiveBadMagicNumber
            } else {
                ZstdError::UnknownFrameMagic
            });
        }
        pos += 4;
        let fd = *input.get(pos).ok_or(ZstdError::FrameHeaderTruncated)?;
        pos += 1;
        let fcs_flag = fd >> 6;
        let single = fd & 0x20 != 0;
        if fd & 0x08 != 0 {
            return Err(ZstdError::FrameHeaderHasReservedBitSet);
        }
        let has_checksum = fd & 0x04 != 0;
        let dict_flag = fd & 3;
        let mut window: u64 = 0;
        if !single {
            let wd = *input.get(pos).ok_or(ZstdError::FrameHeaderTruncated)?;
            pos += 1;
            let exp = (wd >> 3) as u32;
            let mant = (wd & 7) as u64;
            let base = 1u64 << (10 + exp);
            window = base + (base / 8) * mant;
        }
        let dict_len = match dict_flag {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if input.len() - pos < dict_len {
            return Err(ZstdError::FrameHeaderTruncated);
        }
        let mut dict_id = 0u32;
        for i in 0..dict_len {
            dict_id |= (input[pos + i] as u32) << (8 * i);
        }
        pos += dict_len;
        if dict_id != 0 {
            return Err(ZstdError::DictionaryRequired { dict_id });
        }
        let fcs_len = match fcs_flag {
            0 => {
                if single {
                    1
                } else {
                    0
                }
            }
            1 => 2,
            2 => 4,
            _ => 8,
        };
        if input.len() - pos < fcs_len {
            return Err(ZstdError::FrameHeaderTruncated);
        }
        let mut fcs: Option<u64> = None;
        if fcs_len > 0 {
            let mut v = 0u64;
            for i in 0..fcs_len {
                v |= (input[pos + i] as u64) << (8 * i);
            }
            if fcs_len == 2 {
                v += 256;
            }
            fcs = Some(v);
        }
        pos += fcs_len;
        if single {
            window = fcs.unwrap_or(0);
        }

        let frame_start = out.len();
        if let Some(n) = fcs {
            out.reserve(n.min(1 << 28) as usize);
        }
        let mut st = FrameState {
            huf: None,
            ll: None,
            of: None,
            ml: None,
            reps: [1, 4, 8],
        };

        loop {
            if input.len() - pos < 3 {
                return Err(ZstdError::TruncatedBlockData);
            }
            let h = input[pos] as u32
                | ((input[pos + 1] as u32) << 8)
                | ((input[pos + 2] as u32) << 16);
            pos += 3;
            let last = h & 1 != 0;
            let btype = (h >> 1) & 3;
            let bsize = (h >> 3) as usize;
            match btype {
                0 => {
                    if bsize > BLOCK_MAX || input.len() - pos < bsize {
                        return Err(ZstdError::TruncatedBlockData);
                    }
                    out.extend_from_slice(&input[pos..pos + bsize]);
                    pos += bsize;
                }
                1 => {
                    if bsize > BLOCK_MAX || input.len() - pos < 1 {
                        return Err(ZstdError::TruncatedBlockData);
                    }
                    let b = input[pos];
                    pos += 1;
                    let n = out.len() + bsize;
                    out.resize(n, b);
                }
                2 => {
                    if bsize > BLOCK_MAX || input.len() - pos < bsize {
                        return Err(ZstdError::TruncatedBlockData);
                    }
                    decode_block(
                        &input[pos..pos + bsize],
                        &mut st,
                        &mut lits,
                        out,
                        frame_start,
                        window,
                    )?;
                    pos += bsize;
                }
                _ => return Err(ZstdError::ReservedBlockType),
            }
            if last {
                break;
            }
        }
        if let Some(n) = fcs {
            if (out.len() - frame_start) as u64 != n {
                return Err(ZstdError::FrameContentSizeMismatch);
            }
        }
        if has_checksum {
            if input.len() - pos < 4 {
                return Err(ZstdError::ContentChecksumTruncated);
            }
            let expect = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
            pos += 4;
            if (xxh64(&out[frame_start..], 0) & 0xFFFF_FFFF) as u32 != expect {
                return Err(ZstdError::ContentChecksumMismatch);
            }
        }
        frames += 1;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Frame encoding (RFC 8878)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Seq {
    llen: u32,
    /// Actual backward match distance (>= 1, <= 128 KiB; encoded as off_val = offset + 3).
    offset: u32,
    mlen: u32,
}

fn ll_code(llen: u32) -> (u8, u64, u32) {
    let idx = LL_BASE.partition_point(|&b| b <= llen) - 1;
    (idx as u8, (llen - LL_BASE[idx]) as u64, LL_BITS[idx] as u32)
}

fn ml_code(mlen: u32) -> (u8, u64, u32) {
    let idx = ML_BASE.partition_point(|&b| b <= mlen) - 1;
    (idx as u8, (mlen - ML_BASE[idx]) as u64, ML_BITS[idx] as u32)
}

fn of_code(offset: u32) -> (u8, u64, u32) {
    let off_val = offset + 3;
    let ofc = 31 - off_val.leading_zeros();
    let extra = (off_val - (1u32 << ofc)) as u64;
    (ofc as u8, extra, ofc)
}

fn write_raw_literals(lits: &[u8], out: &mut Vec<u8>) {
    let n = lits.len();
    if n < 32 {
        out.push((n as u8) << 3);
    } else if n < 4096 {
        let h = ((n << 4) | 0b0100) as u16;
        out.extend_from_slice(&h.to_le_bytes());
    } else {
        let h = ((n as u32) << 4) | 0b1100;
        out.push(h as u8);
        out.push((h >> 8) as u8);
        out.push((h >> 16) as u8);
    }
    out.extend_from_slice(lits);
}

fn try_compress_block(block: &[u8]) -> Option<Vec<u8>> {
    if block.len() < 16 {
        return None;
    }
    const HASH_BITS: usize = 14;
    let mut table = vec![usize::MAX; 1 << HASH_BITS];
    let hash4 = |p: usize| -> usize {
        let v = u32::from_le_bytes(block[p..p + 4].try_into().unwrap());
        ((v.wrapping_mul(2654435761)) >> (32 - HASH_BITS)) as usize
    };

    let mut lits = Vec::with_capacity(block.len());
    let mut seqs: Vec<Seq> = Vec::new();
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = block.len().saturating_sub(8);

    while ip < limit {
        let h = hash4(ip);
        let cand = table[h];
        table[h] = ip;
        if cand != usize::MAX
            && ip > cand
            && ip - cand <= (1 << 17)
            && block[cand..cand + 4] == block[ip..ip + 4]
        {
            let max_ml = (block.len() - ip).min(131074);
            let mut mlen = 4usize;
            while mlen < max_ml && block[cand + mlen] == block[ip + mlen] {
                mlen += 1;
            }
            let llen = ip - anchor;
            lits.extend_from_slice(&block[anchor..ip]);
            seqs.push(Seq {
                llen: llen as u32,
                offset: (ip - cand) as u32,
                mlen: mlen as u32,
            });
            ip += mlen;
            anchor = ip;
            if ip < limit {
                table[hash4(ip - 1)] = ip - 1;
            }
            continue;
        }
        ip += 1;
    }
    if seqs.is_empty() {
        return None;
    }
    lits.extend_from_slice(&block[anchor..]);

    let mut out = Vec::with_capacity(lits.len() + seqs.len() * 4 + 8);
    write_raw_literals(&lits, &mut out);

    let nseq = seqs.len();
    if nseq < 128 {
        out.push(nseq as u8);
    } else if nseq < 0x7F00 {
        out.push(((nseq >> 8) + 128) as u8);
        out.push((nseq & 0xFF) as u8);
    } else {
        let adj = nseq - 0x7F00;
        out.push(255);
        out.push((adj & 0xFF) as u8);
        out.push(((adj >> 8) & 0xFF) as u8);
    }
    // Predefined_Mode (0) for LL, OF, and ML -> modes byte = 0x00.
    out.push(0x00);

    let ll_tab = predefined_ll();
    let of_tab = predefined_of();
    let ml_tab = predefined_ml();

    let last = seqs[nseq - 1];
    let (llc_last, ll_ext_last, ll_nb_last) = ll_code(last.llen);
    let (mlc_last, ml_ext_last, ml_nb_last) = ml_code(last.mlen);
    let (ofc_last, of_ext_last, of_nb_last) = of_code(last.offset);

    let mut s_ll = ll_tab.initial_state(llc_last);
    let mut s_ml = ml_tab.initial_state(mlc_last);
    let mut s_of = of_tab.initial_state(ofc_last);

    let mut bw = FwdBits::default();
    bw.push(ll_ext_last, ll_nb_last);
    bw.push(ml_ext_last, ml_nb_last);
    bw.push(of_ext_last, of_nb_last);

    for i in (0..nseq - 1).rev() {
        let sq = seqs[i];
        let (llc, ll_ext, ll_nb) = ll_code(sq.llen);
        let (mlc, ml_ext, ml_nb) = ml_code(sq.mlen);
        let (ofc, of_ext, of_nb) = of_code(sq.offset);

        let (prev_of, of_fse_bits, of_fse_nb) = of_tab.encode_step(s_of, ofc);
        let (prev_ml, ml_fse_bits, ml_fse_nb) = ml_tab.encode_step(s_ml, mlc);
        let (prev_ll, ll_fse_bits, ll_fse_nb) = ll_tab.encode_step(s_ll, llc);
        s_of = prev_of;
        s_ml = prev_ml;
        s_ll = prev_ll;

        bw.push(of_fse_bits, of_fse_nb);
        bw.push(ml_fse_bits, ml_fse_nb);
        bw.push(ll_fse_bits, ll_fse_nb);

        bw.push(ll_ext, ll_nb);
        bw.push(ml_ext, ml_nb);
        bw.push(of_ext, of_nb);
    }

    bw.push(s_ml as u64, ml_tab.al);
    bw.push(s_of as u64, of_tab.al);
    bw.push(s_ll as u64, ll_tab.al);

    out.extend_from_slice(&bw.finish_with_sentinel());
    if out.len() < block.len() {
        Some(out)
    } else {
        None
    }
}

fn push_block_header(out: &mut Vec<u8>, last: bool, btype: u32, bsize: usize) {
    let h = (last as u32) | (btype << 1) | ((bsize as u32) << 3);
    out.push(h as u8);
    out.push((h >> 8) as u8);
    out.push((h >> 16) as u8);
}

enum EncodedBlock {
    Rle,
    Compressed(Vec<u8>),
    Raw,
}

fn encode_block(chunk: &[u8]) -> EncodedBlock {
    let first = chunk[0];
    if chunk.len() > 1 && chunk.iter().all(|&b| b == first) {
        EncodedBlock::Rle
    } else if let Some(comp) = try_compress_block(chunk) {
        EncodedBlock::Compressed(comp)
    } else {
        EncodedBlock::Raw
    }
}

/// Inputs below this size are compressed on the calling thread; thread startup would dominate.
const PARALLEL_MIN_BYTES: usize = 1 << 20;

/// Process-wide count of helper threads currently compressing.
static ACTIVE_HELPERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Reserved helper-thread slots, released on drop.
struct HelperBudget(usize, &'static std::sync::atomic::AtomicUsize);

impl HelperBudget {
    /// Reserves up to `want` helper slots, never letting the process-wide total exceed the
    /// number of cores (the compressing caller itself is not counted).
    fn reserve(want: usize) -> Self {
        let cap = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self::reserve_in(&ACTIVE_HELPERS, cap, want)
    }

    fn reserve_in(
        counter: &'static std::sync::atomic::AtomicUsize,
        cap: usize,
        want: usize,
    ) -> Self {
        use std::sync::atomic::Ordering::Relaxed;
        let mut cur = counter.load(Relaxed);
        loop {
            let grant = want.min(cap.saturating_sub(cur));
            if grant == 0 {
                return Self(0, counter);
            }
            match counter.compare_exchange_weak(cur, cur + grant, Relaxed, Relaxed) {
                Ok(_) => return Self(grant, counter),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for HelperBudget {
    fn drop(&mut self) {
        self.1
            .fetch_sub(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Encodes every block independently (blocks never reference earlier blocks), spreading the
/// work over spare cores for large inputs. The result is identical to a serial pass.
fn encode_blocks(data: &[u8], total_blocks: usize) -> Vec<EncodedBlock> {
    let want = if data.len() >= PARALLEL_MIN_BYTES {
        total_blocks.min(16)
    } else {
        1
    };
    let helpers = HelperBudget::reserve(want.saturating_sub(1));
    if helpers.0 == 0 {
        return data.chunks(BLOCK_MAX).map(encode_block).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut slots: Vec<Option<EncodedBlock>> = (0..total_blocks).map(|_| None).collect();
    let results = std::sync::Mutex::new(&mut slots);
    let work = || {
        // Claim runs of blocks to keep the lock rare.
        const RUN: usize = 8;
        loop {
            let start = next.fetch_add(RUN, std::sync::atomic::Ordering::Relaxed);
            if start >= total_blocks {
                break;
            }
            let end = (start + RUN).min(total_blocks);
            let done: Vec<EncodedBlock> = (start..end)
                .map(|i| {
                    let lo = i * BLOCK_MAX;
                    encode_block(&data[lo..(lo + BLOCK_MAX).min(data.len())])
                })
                .collect();
            let mut guard = results.lock().unwrap();
            for (k, b) in done.into_iter().enumerate() {
                guard[start + k] = Some(b);
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..helpers.0 {
            // A failed spawn only costs parallelism: the other threads drain the queue.
            let _ = std::thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    drop(helpers);
    slots.into_iter().map(|b| b.unwrap()).collect()
}

/// Compresses `data` into a single RFC 8878 Zstandard frame with a 32-bit xxHash-64 checksum.
pub fn compress(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().min(65536) + 18);
    out.extend_from_slice(&MAGIC.to_le_bytes());
    // Frame_Header_Descriptor: Content_Checksum_Flag (0x04) + 128 KiB window descriptor (0x38 => exp=7 -> 128 KiB).
    // Include Frame_Content_Size (4 bytes if <= u32::MAX, else 8 bytes) so receivers can pre-size buffers.
    if data.len() <= u32::MAX as usize {
        // FCS_Field_Size = 2 (4 bytes), Single_Segment = 0, Content_Checksum = 1 => (2 << 6) | 0x04 = 0x84.
        out.push(0x84);
        out.push(0x38); // Window_Descriptor: exp = 7 (1 << 17 = 128 KiB), mantissa = 0
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    } else {
        // FCS_Field_Size = 3 (8 bytes), Content_Checksum = 1 => (3 << 6) | 0x04 = 0xC4.
        out.push(0xC4);
        out.push(0x38);
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    }

    if data.is_empty() {
        push_block_header(&mut out, true, 0, 0);
    } else {
        let total_blocks = data.len().div_ceil(BLOCK_MAX);
        let encoded = encode_blocks(data, total_blocks);
        for (idx, (chunk, comp)) in data.chunks(BLOCK_MAX).zip(encoded).enumerate() {
            let last = idx + 1 == total_blocks;
            match comp {
                EncodedBlock::Rle => {
                    push_block_header(&mut out, last, 1, chunk.len());
                    out.push(chunk[0]);
                }
                EncodedBlock::Compressed(comp) => {
                    push_block_header(&mut out, last, 2, comp.len());
                    out.extend_from_slice(&comp);
                }
                EncodedBlock::Raw => {
                    push_block_header(&mut out, last, 0, chunk.len());
                    out.extend_from_slice(chunk);
                }
            }
        }
    }

    let csum = (xxh64(data, 0) & 0xFFFF_FFFF) as u32;
    out.extend_from_slice(&csum.to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// Content checksum: xxHash-64
// ---------------------------------------------------------------------------

pub fn xxh64(data: &[u8], seed: u64) -> u64 {
    let prime1 = 0x9E3779B185EBCA87u64;
    let prime2 = 0xC2B2AE3D27D4EB4Fu64;
    let prime3 = 0x165667B19E3779F9u64;
    let prime4 = 0x85EBCA77C2B2AE63u64;
    let prime5 = 0x27D4EB2F165667C5u64;

    let round = |acc: u64, val: u64| {
        acc.wrapping_add(val.wrapping_mul(prime2))
            .rotate_left(31)
            .wrapping_mul(prime1)
    };
    let merge_round = |acc: u64, val: u64| {
        let v = round(0, val);
        (acc ^ v).wrapping_mul(prime1).wrapping_add(prime4)
    };

    let len = data.len();
    let mut h64 = if len >= 32 {
        let mut v1 = seed.wrapping_add(prime1).wrapping_add(prime2);
        let mut v2 = seed.wrapping_add(prime2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(prime1);

        for chunk in data[..len - len % 32].as_chunks::<32>().0 {
            let u0 = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
            let u1 = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
            let u2 = u64::from_le_bytes(chunk[16..24].try_into().unwrap());
            let u3 = u64::from_le_bytes(chunk[24..32].try_into().unwrap());

            v1 = round(v1, u0);
            v2 = round(v2, u1);
            v3 = round(v3, u2);
            v4 = round(v4, u3);
        }

        let mut h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h = merge_round(h, v1);
        h = merge_round(h, v2);
        h = merge_round(h, v3);
        h = merge_round(h, v4);
        h
    } else {
        seed.wrapping_add(prime5)
    };

    h64 = h64.wrapping_add(len as u64);

    let mut i = len - len % 32;
    while i + 8 <= len {
        let u = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        let k1 = round(0, u);
        h64 = (h64 ^ k1)
            .rotate_left(27)
            .wrapping_mul(prime1)
            .wrapping_add(prime4);
        i += 8;
    }
    if i + 4 <= len {
        let u = u32::from_le_bytes(data[i..i + 4].try_into().unwrap()) as u64;
        h64 = (h64 ^ (u.wrapping_mul(prime1)))
            .rotate_left(23)
            .wrapping_mul(prime2)
            .wrapping_add(prime3);
        i += 4;
    }
    while i < len {
        let u = data[i] as u64;
        h64 = (h64 ^ (u.wrapping_mul(prime5)))
            .rotate_left(11)
            .wrapping_mul(prime1);
        i += 1;
    }

    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(prime2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(prime3);
    h64 ^= h64 >> 32;

    h64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_empty_rle_raw_and_compressed_multi_block() {
        for sample in [
            Vec::new(),
            b"x".to_vec(),
            b"short raw sample".to_vec(),
            vec![b'A'; 50_000],
            b"hello world! ".repeat(5_000),
            (0..300_000u32)
                .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0x3f) as u8)
                .collect::<Vec<u8>>(),
            (0..4096u32)
                .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
                .collect::<Vec<u8>>(),
        ] {
            let compressed = compress(&sample);
            let decoded = decompress(&compressed).expect("decompress must succeed");
            assert_eq!(decoded, sample);
        }
        // Repetitive text must genuinely shrink.
        let rep = b"bazel remote execution zstd bytestream chunk ".repeat(1_000);
        let comp = compress(&rep);
        assert!(
            comp.len() * 4 < rep.len(),
            "{} vs {}",
            comp.len(),
            rep.len()
        );
    }

    #[test]
    fn corrupt_checksum_is_rejected() {
        let mut comp = compress(b"verify checksums on zstd frames".repeat(20).as_slice());
        let last = comp.len() - 1;
        comp[last] ^= 0xff;
        assert!(decompress(&comp).is_err());
    }
}

#[cfg(test)]
mod error_message_tests {
    use super::*;

    #[test]
    fn error_messages_are_unchanged() {
        assert_eq!(
            decompress(b"abc").unwrap_err().to_string(),
            "Zstd frame header truncated"
        );
        assert_eq!(
            decompress(&[0u8; 8]).unwrap_err().to_string(),
            "Not a zstd archive (bad magic number)"
        );
        let mut z = compress(b"hello hello hello");
        z.truncate(z.len() - 6);
        assert!(decompress(&z).is_err());
        assert_eq!(
            ZstdError::InvalidMatchOffset {
                offset: 9,
                out_len: 3
            }
            .to_string(),
            "Invalid zstd match offset: 9 (out len is 3)"
        );
        assert_eq!(
            ZstdError::DictionaryRequired { dict_id: 7 }.to_string(),
            "Zstd frame requires dictionary 7, which is not supported"
        );
    }
}

#[cfg(test)]
mod parallel_tests {
    use super::*;

    #[test]
    fn parallel_compress_matches_serial_and_roundtrips() {
        // Mixed blocks: compressible text, incompressible noise, and runs.
        let mut data = Vec::new();
        let mut x = 12345u64;
        for blk in 0..40usize {
            for i in 0..BLOCK_MAX {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                data.push(match blk % 3 {
                    0 => b"hello world "[i % 12],
                    1 => (x >> 33) as u8,
                    _ => 7,
                });
            }
        }
        data.extend_from_slice(b"tail");
        let total = data.len().div_ceil(BLOCK_MAX);
        let par = encode_blocks(&data, total);
        let ser: Vec<EncodedBlock> = data.chunks(BLOCK_MAX).map(encode_block).collect();
        assert_eq!(par.len(), ser.len());
        for (a, b) in par.iter().zip(&ser) {
            match (a, b) {
                (EncodedBlock::Rle, EncodedBlock::Rle) | (EncodedBlock::Raw, EncodedBlock::Raw) => {
                }
                (EncodedBlock::Compressed(x), EncodedBlock::Compressed(y)) => assert_eq!(x, y),
                _ => panic!("block kind mismatch"),
            }
        }
        assert_eq!(decompress(&compress(&data)).unwrap(), data);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn concurrent_compressions_stay_within_the_helper_budget() {
        let data: Vec<u8> = (0..(3u32 << 20)).map(|i| (i % 97) as u8).collect();
        let cap = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    assert!(ACTIVE_HELPERS.load(std::sync::atomic::Ordering::Relaxed) <= cap);
                    assert_eq!(decompress(&compress(&data)).unwrap(), data);
                });
            }
        });
        // The budget is process-wide, so other tests compressing large inputs in this binary may
        // still hold slots here. A leak never drains; in-flight work does.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while ACTIVE_HELPERS.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "helper budget slots leaked: {}",
                ACTIVE_HELPERS.load(std::sync::atomic::Ordering::Relaxed)
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod budget_release_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    // A private counter, so other tests using the process-wide budget cannot interfere.
    static LOCAL: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn reservations_are_capped_and_released_on_drop_even_when_unwinding() {
        let held = HelperBudget::reserve_in(&LOCAL, 4, 3);
        assert_eq!((held.0, LOCAL.load(Relaxed)), (3, 3));
        // Only one slot is left under the cap of 4.
        let second = HelperBudget::reserve_in(&LOCAL, 4, 3);
        assert_eq!((second.0, LOCAL.load(Relaxed)), (1, 4));
        let none = HelperBudget::reserve_in(&LOCAL, 4, 2);
        assert_eq!((none.0, LOCAL.load(Relaxed)), (0, 4));
        drop(none);
        drop(second);
        assert_eq!(LOCAL.load(Relaxed), 3);
        let res = std::panic::catch_unwind(move || {
            let _held = held;
            panic!("boom");
        });
        assert!(res.is_err());
        assert_eq!(LOCAL.load(Relaxed), 0, "slots leaked after unwind");
    }
}
