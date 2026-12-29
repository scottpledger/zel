//! Pure Rust archive extraction: inflate (RFC 1951), gzip (RFC 1952), zip, tar (ustar, pax,
//! GNU long names) and ar/deb, following the semantics of Bazel's `DecompressorValue`,
//! `StripPrefixedPath`, `ZipDecompressor` and `CompressedTarFunction`.
//!
//! Regular files retain archive mtimes and Unix mode bits where the format exposes them,
//! including Bazel 9.3.2's gzip timestamp scaling and Unix negative-fractional-time errors.
//! Single-stream compressors and 7z use file-creation permissions (including umask); 7z
//! Unix attributes are ignored, matching Bazel. Compressor filename aliases are
//! case-insensitive, but archive autodetection still requires a lowercase suffix or an explicit type.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ===========================================================================
// CRC32
// ===========================================================================

/// Slice-by-8 tables: `t[0]` is the usual byte table, `t[k][i]` is the CRC of byte `i` followed
/// by `k` zero bytes.
fn crc_tables() -> &'static [[u32; 256]; 8] {
    use std::sync::OnceLock;
    static T: OnceLock<[[u32; 256]; 8]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for (i, e) in t[0].iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB88320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        for k in 1..8 {
            for i in 0..256 {
                let prev = t[k - 1][i];
                t[k][i] = t[0][(prev & 0xFF) as usize] ^ (prev >> 8);
            }
        }
        t
    })
}

/// CRC-32 (IEEE) of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    let t = crc_tables();
    let mut c = 0xFFFF_FFFFu32;
    let (chunks, remainder) = data.as_chunks::<8>();
    for ch in chunks {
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
    for &b in remainder {
        c = t[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

// ===========================================================================
// Inflate
// ===========================================================================

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader {
            data,
            pos: 0,
            buf: 0,
            cnt: 0,
        }
    }
    #[inline]
    fn refill(&mut self) {
        while self.cnt <= 56 && self.pos < self.data.len() {
            self.buf |= (self.data[self.pos] as u64) << self.cnt;
            self.pos += 1;
            self.cnt += 8;
        }
    }
    fn bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        if self.cnt < n {
            self.refill();
            if self.cnt < n {
                return Err("Unexpected end of deflate stream".to_string());
            }
        }
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.cnt -= n;
        Ok(v)
    }
}

struct Huff {
    table: Vec<u32>,
    bits: u32,
}

impl Huff {
    fn build(lengths: &[u8]) -> Result<Huff, String> {
        let mut count = [0i32; 16];
        for &l in lengths {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut left = 1i32;
        let mut max_len = 0;
        for (len, &c) in count.iter().enumerate().skip(1) {
            left <<= 1;
            left -= c;
            if left < 0 {
                return Err("Invalid deflate stream: oversubscribed Huffman code".to_string());
            }
            if c > 0 {
                max_len = len;
            }
        }
        let bits = max_len.max(1) as u32;
        let size = 1usize << bits;
        let mut table = vec![0u32; size];
        let mut next = [0u32; 17];
        let mut code = 0u32;
        for len in 1..16 {
            code = (code + count[len - 1] as u32) << 1;
            next[len] = code;
        }
        for (sym, &l) in lengths.iter().enumerate() {
            if l == 0 {
                continue;
            }
            let l = l as u32;
            let c = next[l as usize];
            next[l as usize] += 1;
            let rev = c.reverse_bits() >> (32 - l);
            let entry = ((sym as u32) << 4) | l;
            let mut idx = rev as usize;
            while idx < size {
                table[idx] = entry;
                idx += 1 << l;
            }
        }
        Ok(Huff { table, bits })
    }

    #[inline]
    fn decode(&self, br: &mut BitReader) -> Result<usize, String> {
        if br.cnt < self.bits {
            br.refill();
        }
        let e = self.table[(br.buf & ((1u64 << self.bits) - 1)) as usize];
        let len = e & 15;
        if len == 0 || len > br.cnt {
            return Err(if len == 0 && br.cnt >= self.bits {
                "Invalid deflate stream: bad Huffman code".to_string()
            } else {
                "Unexpected end of deflate stream".to_string()
            });
        }
        br.buf >>= len;
        br.cnt -= len;
        Ok((e >> 4) as usize)
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const LEN64_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 3,
];
const LEN64_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 16,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const DIST64_BASE: [usize; 32] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577, 32769, 49153,
];
const DIST64_EXTRA: [u8; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14,
];

/// Inflate a raw deflate stream. Returns the output and the number of input bytes consumed.
pub fn inflate(data: &[u8]) -> Result<(Vec<u8>, usize), String> {
    inflate_limit(data, usize::MAX)
}

/// Like [`inflate`] but fails if the output would exceed `limit` bytes.
pub fn inflate_limit(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), String> {
    inflate_internal(data, limit, false, 0)
}

/// Inflate a raw Deflate64 stream.
pub fn inflate64(data: &[u8]) -> Result<(Vec<u8>, usize), String> {
    inflate64_limit(data, usize::MAX)
}

/// Like [`inflate64`] but fails if the output would exceed `limit` bytes.
pub fn inflate64_limit(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), String> {
    inflate_internal(data, limit, true, 0)
}

/// `capacity_hint` is only an allocation hint for the output (0 for none); the output still grows
/// past it if needed.
fn inflate_internal(
    data: &[u8],
    limit: usize,
    is_deflate64: bool,
    capacity_hint: usize,
) -> Result<(Vec<u8>, usize), String> {
    let mut br = BitReader::new(data);
    let mut out: Vec<u8> = Vec::new();
    if capacity_hint > 0 {
        let _ = out.try_reserve_exact(capacity_hint.min(limit));
    }
    loop {
        let last = br.bits(1)?;
        let btype = br.bits(2)?;
        match btype {
            0 => {
                // discard to byte boundary and rewind whole bytes held in the buffer
                let drop = br.cnt % 8;
                br.buf >>= drop;
                br.cnt -= drop;
                br.pos -= (br.cnt / 8) as usize;
                br.buf = 0;
                br.cnt = 0;
                if br.pos + 4 > data.len() {
                    return Err("Unexpected end of deflate stream".to_string());
                }
                let len = u16::from_le_bytes([data[br.pos], data[br.pos + 1]]) as usize;
                let nlen = u16::from_le_bytes([data[br.pos + 2], data[br.pos + 3]]) as usize;
                if len != (!nlen & 0xFFFF) {
                    return Err("Invalid deflate stream: stored block length mismatch".to_string());
                }
                br.pos += 4;
                if br.pos + len > data.len() {
                    return Err("Unexpected end of deflate stream".to_string());
                }
                if out.len() + len > limit {
                    out.extend_from_slice(&data[br.pos..br.pos + (limit - out.len())]);
                    crate::codecs::stash_partial(out);
                    return Err("Deflate output exceeds size limit".to_string());
                }
                out.extend_from_slice(&data[br.pos..br.pos + len]);
                br.pos += len;
            }
            1 | 2 => {
                let (lit, dist) = if btype == 1 {
                    let mut l = [0u8; 288];
                    for (i, v) in l.iter_mut().enumerate() {
                        *v = match i {
                            0..=143 => 8,
                            144..=255 => 9,
                            256..=279 => 7,
                            _ => 8,
                        };
                    }
                    let dist_lengths = if is_deflate64 {
                        vec![5u8; 32]
                    } else {
                        vec![5u8; 30]
                    };
                    (Huff::build(&l)?, Huff::build(&dist_lengths)?)
                } else {
                    read_dynamic(&mut br, is_deflate64)?
                };
                loop {
                    let sym = lit.decode(&mut br)?;
                    match sym.cmp(&256) {
                        std::cmp::Ordering::Less => {
                            if out.len() >= limit {
                                crate::codecs::stash_partial(out);
                                return Err("Deflate output exceeds size limit".to_string());
                            }
                            out.push(sym as u8);
                        }
                        std::cmp::Ordering::Equal => break,
                        std::cmp::Ordering::Greater => {
                            let s = sym - 257;
                            if s >= 29 {
                                return Err("Invalid deflate stream: bad length code".to_string());
                            }
                            let len = if is_deflate64 {
                                LEN64_BASE[s] + br.bits(LEN64_EXTRA[s] as u32)? as usize
                            } else {
                                LEN_BASE[s] as usize + br.bits(LEN_EXTRA[s] as u32)? as usize
                            };
                            let ds = dist.decode(&mut br)?;
                            let max_d_codes = if is_deflate64 { 32 } else { 30 };
                            if ds >= max_d_codes {
                                return Err("Invalid deflate stream: bad distance code".to_string());
                            }
                            let d = if is_deflate64 {
                                DIST64_BASE[ds] + br.bits(DIST64_EXTRA[ds] as u32)? as usize
                            } else {
                                DIST_BASE[ds] as usize + br.bits(DIST_EXTRA[ds] as u32)? as usize
                            };
                            if d > out.len() {
                                return Err(
                                    "Invalid deflate stream: distance too far back".to_string()
                                );
                            }
                            if out.len() + len > limit {
                                let start = out.len() - d;
                                while out.len() < limit {
                                    let b = out[start + (out.len() - (start + d))];
                                    out.push(b);
                                }
                                crate::codecs::stash_partial(out);
                                return Err("Deflate output exceeds size limit".to_string());
                            }
                            let start = out.len() - d;
                            if d >= len {
                                out.extend_from_within(start..start + len);
                            } else {
                                for i in 0..len {
                                    let b = out[start + i];
                                    out.push(b);
                                }
                            }
                        }
                    }
                }
            }
            _ => return Err("Invalid deflate stream: bad block type".to_string()),
        }
        if last == 1 {
            break;
        }
    }
    let consumed = br.pos - (br.cnt / 8) as usize;
    Ok((out, consumed))
}

fn read_dynamic(br: &mut BitReader, is_deflate64: bool) -> Result<(Huff, Huff), String> {
    let hlit = br.bits(5)? as usize + 257;
    let hdist = br.bits(5)? as usize + 1;
    let hclen = br.bits(4)? as usize + 4;
    let max_hlit = if is_deflate64 { 288 } else { 286 };
    let max_hdist = if is_deflate64 { 32 } else { 30 };
    if hlit > max_hlit || hdist > max_hdist {
        return Err("Invalid deflate stream: too many length or distance codes".to_string());
    }
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut cl = [0u8; 19];
    for &o in ORDER.iter().take(hclen) {
        cl[o] = br.bits(3)? as u8;
    }
    let clh = Huff::build(&cl)?;
    let mut lengths = vec![0u8; hlit + hdist];
    let mut i = 0;
    while i < hlit + hdist {
        let sym = clh.decode(br)?;
        if sym < 16 {
            lengths[i] = sym as u8;
            i += 1;
        } else {
            let (val, rep) = match sym {
                16 => {
                    if i == 0 {
                        return Err(
                            "Invalid deflate stream: repeat with no previous length".to_string()
                        );
                    }
                    (lengths[i - 1], 3 + br.bits(2)? as usize)
                }
                17 => (0, 3 + br.bits(3)? as usize),
                _ => (0, 11 + br.bits(7)? as usize),
            };
            if i + rep > hlit + hdist {
                return Err("Invalid deflate stream: too many code lengths".to_string());
            }
            for _ in 0..rep {
                lengths[i] = val;
                i += 1;
            }
        }
    }
    if lengths[256] == 0 {
        return Err("Invalid deflate stream: missing end-of-block code".to_string());
    }
    Ok((
        Huff::build(&lengths[..hlit])?,
        Huff::build(&lengths[hlit..])?,
    ))
}

// ===========================================================================
// Gzip
// ===========================================================================

/// Decompress a gzip file (possibly multi-member), verifying CRC-32 and ISIZE.
pub fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    gunzip_with_header(data).map(|(b, _)| b)
}

/// Decompress a gzip file, also returning the original filename if present in FNAME header.
pub fn gunzip_with_header(data: &[u8]) -> Result<(Vec<u8>, Option<String>), String> {
    gunzip_with_metadata(data).map(|(data, name, _)| (data, name))
}

fn gunzip_with_metadata(data: &[u8]) -> Result<(Vec<u8>, Option<String>, u32), String> {
    let mut out = Vec::new();
    if data.is_empty() {
        return Err("Not in gzip format".to_string());
    }
    // The trailer's ISIZE is the uncompressed size (mod 2^32) of the last member: allocating it
    // for the first member replaces the doubling growth, whose freed intermediate blocks (up to
    // 256 MB each) sat at 900 MB at the peak of a cold OpenROAD build. It is only a hint, and an
    // unverified one: it is used only for data that starts like gzip, it is ignored above
    // deflate's 1032x maximum expansion, and it never reserves more than 256 MB (larger outputs
    // just grow).
    const MAX_HINT: usize = 256 << 20;
    let mut hint = 0;
    if data.len() >= 18 && data[0] == 0x1f && data[1] == 0x8b {
        let isize = u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap()) as usize;
        if isize <= data.len().saturating_mul(1032) {
            hint = isize.min(MAX_HINT);
        }
    }
    match gunzip_into(data, &mut out, hint) {
        Ok((f, mtime)) => Ok((out, f, mtime)),
        Err(e) => {
            // The reserved hint may not have been filled: do not keep it alive in the stash.
            out.shrink_to_fit();
            crate::codecs::stash_partial(out);
            Err(e)
        }
    }
}

fn gunzip_into(
    data: &[u8],
    out: &mut Vec<u8>,
    capacity_hint: usize,
) -> Result<(Option<String>, u32), String> {
    let mut pos = 0;
    let mut first = true;
    let mut fname = None;
    let mut mtime = 0;
    while pos < data.len() {
        if data.len() - pos < 2 || data[pos] != 0x1f || data[pos + 1] != 0x8b {
            if first {
                return Err("Not in gzip format".to_string());
            }
            return Err("Garbage after a valid .gz stream".to_string());
        }
        first = false;
        if data.len() - pos < 3 {
            return Err("Unexpected end of gzip header".to_string());
        }
        if data[pos + 2] != 8 {
            return Err(format!(
                "Unsupported gzip compression method {}",
                data[pos + 2]
            ));
        }
        if data.len() - pos < 4 {
            return Err("Unexpected end of gzip header".to_string());
        }
        let flg = data[pos + 3];
        if flg & 0xE0 != 0 {
            return Err("Invalid gzip header: reserved flags set".to_string());
        }
        if data.len() - pos < 10 {
            return Err("Unexpected end of gzip header".to_string());
        }
        mtime = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
        let mut p = pos + 10;
        let trunc = || "Unexpected end of gzip header".to_string();
        if flg & 4 != 0 {
            if p + 2 > data.len() {
                return Err(trunc());
            }
            let xlen = u16::from_le_bytes([data[p], data[p + 1]]) as usize;
            p += 2 + xlen;
        }
        if p > data.len() {
            return Err(trunc());
        }
        if flg & 8 != 0 {
            let start = p;
            while p < data.len() && data[p] != 0 {
                p += 1;
            }
            if pos == 0 {
                let s: String = data[start..p].iter().map(|&b| char::from(b)).collect();
                let base = s.rsplit(['/', '\\']).next().unwrap_or(&s);
                if !base.is_empty() {
                    fname = Some(base.to_string());
                }
            }
            p += 1;
        }
        if flg & 16 != 0 {
            while p < data.len() && data[p] != 0 {
                p += 1;
            }
            p += 1;
        }
        if flg & 2 != 0 {
            p += 2;
        }
        if p > data.len() {
            return Err(trunc());
        }
        // Only the first member can use the whole-file hint (it is the last member's size).
        let hint = if pos == 0 { capacity_hint } else { 0 };
        let (member, used) = inflate_internal(&data[p..], usize::MAX, false, hint)?;
        p += used;
        if p + 8 > data.len() {
            return Err("Unexpected end of gzip trailer".to_string());
        }
        let crc = u32::from_le_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]);
        let isize_ = u32::from_le_bytes([data[p + 4], data[p + 5], data[p + 6], data[p + 7]]);
        let crc_ok = crc == crc32(&member);
        let size_ok = isize_ == (member.len() as u32);
        // The first member becomes the output without a copy.
        if out.is_empty() {
            *out = member;
        } else {
            out.extend_from_slice(&member);
        }
        if !crc_ok {
            return Err("Gzip CRC32 mismatch".to_string());
        }
        if !size_ok {
            return Err("Gzip ISIZE mismatch".to_string());
        }
        pos = p + 8;
    }
    Ok((fname, mtime))
}

// ===========================================================================
// Options and type detection
// ===========================================================================

/// Options for [`extract`], mirroring `repository_ctx.extract`.
#[derive(Clone, Debug)]
pub struct ExtractOptions {
    /// `strip_prefix`: leading directory to remove; entries outside it are skipped.
    pub strip_prefix: Option<String>,
    /// `strip_components`: number of leading path segments to remove (exclusive with strip_prefix).
    pub strip_components: usize,
    /// `add_prefix`: directory under `dest` that receives the contents.
    pub add_prefix: String,
    /// `rename_files`: exact entry name (before prefix stripping) -> new name.
    pub rename_files: BTreeMap<String, String>,
    /// Forced archive type (extension without the dot), otherwise detected by file suffix.
    pub archive_type: Option<String>,
    /// Whether absolute symlink targets are allowed (Bazel allows them).
    pub allow_absolute: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        ExtractOptions {
            strip_prefix: None,
            strip_components: 0,
            add_prefix: String::new(),
            rename_files: BTreeMap::new(),
            archive_type: None,
            allow_absolute: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    Tar,
    TarGz,
    Gz,
    TarXz,
    Xz,
    TarZst,
    Zst,
    TarBz2,
    Bz2,
    Ar,
    SevenZ,
    TarBr,
    Br,
}

/// Extensions in Bazel's lookup order.
const FORMATS: &[(&[&str], ArchiveKind)] = &[
    (
        &["zip", "jar", "war", "aar", "nupkg", "whl"],
        ArchiveKind::Zip,
    ),
    (&["tar"], ArchiveKind::Tar),
    (&["tar.gz", "tgz"], ArchiveKind::TarGz),
    (&["gz"], ArchiveKind::Gz),
    (&["tar.xz", "txz"], ArchiveKind::TarXz),
    (&["xz"], ArchiveKind::Xz),
    (&["tar.zst", "tzst"], ArchiveKind::TarZst),
    (&["zst"], ArchiveKind::Zst),
    (&["tar.bz2", "tbz"], ArchiveKind::TarBz2),
    (&["bz2"], ArchiveKind::Bz2),
    (&["ar", "deb"], ArchiveKind::Ar),
    (&["7z"], ArchiveKind::SevenZ),
];

fn all_extensions(prefix: &str) -> Vec<String> {
    FORMATS
        .iter()
        .flat_map(|(exts, _)| exts.iter())
        .map(|e| format!("{}{}", prefix, e))
        .collect()
}

fn readable_formats(prefix: &str, conjunction: &str) -> String {
    let all = all_extensions(prefix);
    let (last, rest) = all.split_last().unwrap();
    format!("{} {} {}", rest.join(", "), conjunction, last)
}

/// Detect the archive kind from the file's base name suffix (Bazel's `getDecompressor(Path)`).
pub fn detect_kind(archive: &Path) -> Result<ArchiveKind, String> {
    let base = archive
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for (exts, kind) in FORMATS {
        if exts.iter().any(|e| base.ends_with(&format!(".{}", e))) {
            return Ok(*kind);
        }
    }
    Err(format!(
        "Expected a file with a {} suffix (got {})",
        readable_formats(".", "or"),
        archive.display()
    ))
}

/// Look up an explicit archive type (Bazel's `getDecompressor(String)`).
pub fn kind_for_type(t: &str) -> Result<ArchiveKind, String> {
    for (exts, kind) in FORMATS {
        if exts.contains(&t) {
            return Ok(*kind);
        }
    }
    Err(format!(
        "No decompressor found for type {}. Available types are: {}",
        t,
        readable_formats("", "or")
    ))
}

fn unsupported(kind: ArchiveKind) -> String {
    format!(
        "Unsupported archive format {:?}: this codec is not implemented natively",
        kind
    )
}

// ===========================================================================
// Path helpers (Bazel PathFragment semantics)
// ===========================================================================

/// Normalise a path: drop empty and `.` segments, resolve `..` where possible (leading `..`
/// is preserved), make absolute paths relative.
pub(crate) fn normalize(path: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(l) if l != "..") {
                    out.pop();
                } else {
                    out.push("..".to_string());
                }
            }
            s => out.push(s.to_string()),
        }
    }
    out
}

#[derive(Clone, Debug)]
pub(crate) struct Deprefixed {
    pub(crate) segs: Vec<String>,
    pub(crate) found: bool,
    pub(crate) skip: bool,
}

/// Strips `prefix` from a symlink target when applicable (`StripPrefixedPath.maybeDeprefixSymlinkTarget`).
pub(crate) fn maybe_deprefix_symlink(
    target: &str,
    prefix: &[String],
    strip_components: usize,
    root: &Path,
) -> String {
    if target.starts_with('/') {
        let tdp = deprefix(target, prefix, strip_components);
        let root_norm = zel_vfs::path_encoding::slash_separated(root);
        let root_trimmed = root_norm.trim_end_matches('/');
        if tdp.segs.is_empty() {
            return if root_trimmed.is_empty() {
                "/".to_string()
            } else {
                root_trimmed.to_string()
            };
        }
        return format!("{root_trimmed}/{}", tdp.segs.join("/"));
    }
    let segs = normalize(target);
    let stripped = if strip_components != 0
        && segs.len() >= strip_components
        && !segs.iter().take(strip_components).any(|s| s == "..")
    {
        segs[strip_components..].to_vec()
    } else if !prefix.is_empty() && segs.len() >= prefix.len() && segs[..prefix.len()] == *prefix {
        segs[prefix.len()..].to_vec()
    } else {
        segs
    };
    if stripped.is_empty() {
        if target.is_empty() {
            String::new()
        } else {
            ".".to_string()
        }
    } else {
        stripped.join("/")
    }
}

pub(crate) fn deprefix(name: &str, prefix: &[String], strip_components: usize) -> Deprefixed {
    let segs = normalize(name);
    if strip_components != 0 {
        if segs.len() <= strip_components {
            return Deprefixed {
                segs: Vec::new(),
                found: false,
                skip: true,
            };
        }
        return Deprefixed {
            segs: segs[strip_components..].to_vec(),
            found: false,
            skip: false,
        };
    }
    if prefix.is_empty() {
        return Deprefixed {
            segs,
            found: false,
            skip: false,
        };
    }
    if segs.len() >= prefix.len() && segs[..prefix.len()] == *prefix {
        let rest = segs[prefix.len()..].to_vec();
        let skip = rest.is_empty();
        Deprefixed {
            segs: rest,
            found: true,
            skip,
        }
    } else {
        Deprefixed {
            segs,
            found: false,
            skip: true,
        }
    }
}

fn prefix_not_found(prefix: &str, available: &BTreeSet<String>) -> String {
    let mut msg = format!(
        "Prefix \"{}\" was given, but not found in the archive. ",
        prefix
    );
    if available.is_empty() {
        msg.push_str(
            "We could not find any directory in this archive (maybe there is no need for `strip_prefix`?)",
        );
    } else {
        msg.push_str("Here are possible prefixes for this archive: ");
        let v: Vec<&str> = available.iter().map(std::string::String::as_str).collect();
        let _ = write!(msg, "\"{}\".", v.join("\", \""));
    }
    msg
}

// ===========================================================================
// Generic entry processing
// ===========================================================================

#[derive(Debug, Clone)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink(String),
    Hardlink(String),
}

#[derive(Debug, Clone)]
enum Data {
    None,
    /// Zip entry read lazily like Java: (local header offset, uncompressed size, method, archive base name).
    Zip(usize, usize, u16, String),
    /// Uncompressed bytes at buf[start..start+len].
    Raw(usize, usize),
    /// GNU sparse tar payload: packed bytes at `buf[data_start..data_start+stored_size]`,
    /// expanded length `realsize`, and `(offset, numbytes)` chunks.
    Sparse {
        data_start: usize,
        stored_size: usize,
        realsize: usize,
        chunks: Vec<(usize, usize)>,
    },
    /// Deflated bytes at buf[start..start+len]; expected uncompressed size and crc.
    #[allow(dead_code)]
    Deflated(usize, usize, usize, u32),
    /// Deflate64 bytes at buf[start..start+len]; expected uncompressed size and crc.
    #[allow(dead_code)]
    Deflated64(usize, usize, usize, u32),
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    kind: Kind,
    #[allow(dead_code)]
    mode: u32,
    mtime: Option<SystemTime>,
    data: Data,
}

fn unix_time(seconds: i64) -> Result<SystemTime, String> {
    let duration = Duration::from_secs(seconds.unsigned_abs());
    if seconds < 0 {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
    .ok_or_else(|| "Archive timestamp is out of range".to_string())
}

fn pax_time(value: &str) -> Result<SystemTime, String> {
    let (negative, value) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let seconds: u64 = whole.parse().map_err(|_| "Invalid PAX timestamp")?;
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Invalid PAX timestamp".into());
    }
    let mut millis = 0u32;
    for digit in fraction.bytes().take(3) {
        millis = millis * 10 + u32::from(digit - b'0');
    }
    for _ in fraction.len().min(3)..3 {
        millis *= 10;
    }
    let duration = Duration::new(seconds, millis * 1_000_000);
    if negative {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
    .ok_or_else(|| "Archive timestamp is out of range".to_string())
}

fn set_mtime(path: &Path, time: SystemTime) -> Result<(), String> {
    #[cfg(unix)]
    if time
        .duration_since(UNIX_EPOCH)
        .is_err_and(|e| e.duration().subsec_millis() != 0)
    {
        // Bazel 9.3.2 passes negative fractional microseconds to utimes, which rejects them.
        return Err(io_err(
            "Failed to set modification time",
            path,
            std::io::Error::from_raw_os_error(libc::EINVAL),
        ));
    }
    #[cfg(not(windows))]
    let file = fs::File::open(path).map_err(|e| io_err("Failed to open", path, e))?;
    #[cfg(windows)]
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| io_err("Failed to open", path, e))?;
    file.set_times(fs::FileTimes::new().set_modified(time))
        .map_err(|e| io_err("Failed to set modification time", path, e))
}

fn set_gzip_mtime(path: &Path, mtime: u32) -> Result<(), String> {
    // GzFunction multiplies Commons Compress's millisecond metadata by 1000.
    #[cfg(not(windows))]
    {
        set_mtime(path, unix_time(i64::from(mtime) * 1000)?)
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn SetFileTime(
                handle: *mut std::ffi::c_void,
                creation: *const FileTime,
                access: *const FileTime,
                modified: *const FileTime,
            ) -> i32;
        }

        // Java File.setLastModified converts directly to FILETIME, with wrapping
        // arithmetic, rather than imposing Rust SystemTime's signed range.
        let ticks = (u64::from(mtime) * 1_000_000 + 11_644_473_600_000).wrapping_mul(10_000);
        let time = FileTime {
            low: ticks as u32,
            high: (ticks >> 32) as u32,
        };
        let file = fs::OpenOptions::new()
            .access_mode(0x0100) // FILE_WRITE_ATTRIBUTES
            .open(path)
            .map_err(|e| io_err("Failed to open", path, e))?;
        if unsafe {
            SetFileTime(
                file.as_raw_handle(),
                std::ptr::null(),
                std::ptr::null(),
                &time,
            )
        } == 0
        {
            return Err(io_err(
                "Failed to set modification time",
                path,
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
}

#[cfg(any(unix, windows))]
fn zip_time(date: u16, time: u16) -> Result<SystemTime, String> {
    // mktime interprets DOS fields in the local timezone, as Bazel's Calendar does.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_sec = i32::from(time & 31) * 2;
    tm.tm_min = i32::from((time >> 5) & 63);
    tm.tm_hour = i32::from((time >> 11) & 31);
    tm.tm_mday = i32::from(date & 31);
    tm.tm_mon = i32::from((date >> 5) & 15) - 1;
    tm.tm_year = i32::from((date >> 9) & 127) + 80;
    tm.tm_isdst = -1;
    #[cfg(unix)]
    let seconds = unsafe { libc::mktime(&mut tm) };
    #[cfg(windows)]
    let seconds = {
        extern "C" {
            fn _mktime64(tm: *mut libc::tm) -> i64;
        }
        unsafe { _mktime64(&mut tm) }
    };
    if seconds == -1 {
        return Err("Invalid ZIP timestamp".into());
    }
    if !(80..=207).contains(&tm.tm_year) {
        // CentralDirectoryFileHeader substitutes DOS_EPOCH for dates outside the DOS range.
        return zip_time(0x21, 0);
    }
    unix_time(seconds as i64)
}

#[cfg(not(any(unix, windows)))]
fn zip_time(_date: u16, _time: u16) -> Result<SystemTime, String> {
    Err("ZIP timestamps are unsupported on this platform".into())
}

fn entry_data(buf: &[u8], d: &Data, archive: &Path, name: &str) -> Result<Vec<u8>, String> {
    match d {
        Data::None => Ok(Vec::new()),
        Data::Zip(lho, size, method, base) => zip_entry_bytes(buf, *lho, *size, *method, base),
        Data::Raw(s, l) => Ok(buf[*s..*s + *l].to_vec()),
        Data::Sparse {
            data_start,
            stored_size,
            realsize,
            chunks,
        } => {
            let packed = buf
                .get(*data_start..data_start.saturating_add(*stored_size))
                .ok_or_else(|| {
                    format!(
                        "{}: Unexpected end of tar archive (entry {})",
                        archive.display(),
                        name
                    )
                })?;
            let mut src_pos = 0usize;
            let mut previous_end = 0usize;
            for &(offset, numbytes) in chunks {
                if offset < previous_end || offset > *realsize {
                    return Err(format!(
                        "{}: Corrupted GNU sparse tar entry {}",
                        archive.display(),
                        name
                    ));
                }
                if numbytes == 0 {
                    previous_end = offset;
                    continue;
                }
                let src_end = src_pos.checked_add(numbytes).filter(|&e| e <= packed.len());
                let dst_end = offset.checked_add(numbytes).filter(|&e| e <= *realsize);
                match (src_end, dst_end) {
                    (Some(se), Some(de)) => {
                        src_pos = se;
                        previous_end = de;
                    }
                    _ => {
                        return Err(format!(
                            "{}: Corrupted GNU sparse tar entry {}",
                            archive.display(),
                            name
                        ));
                    }
                }
            }
            if src_pos != packed.len() {
                return Err(format!(
                    "{}: Corrupted GNU sparse tar entry {}",
                    archive.display(),
                    name
                ));
            }
            let mut out = Vec::new();
            out.try_reserve_exact(*realsize).map_err(|_| {
                format!("{}: sparse entry {} is too large", archive.display(), name)
            })?;
            out.resize(*realsize, 0);
            let mut src_pos = 0;
            for &(offset, numbytes) in chunks {
                out[offset..offset + numbytes]
                    .copy_from_slice(&packed[src_pos..src_pos + numbytes]);
                src_pos += numbytes;
            }
            Ok(out)
        }
        Data::Deflated(s, l, size, crc) => {
            let (out, _) = inflate_limit(&buf[*s..*s + *l], *size)
                .map_err(|e| format!("{}: {} (entry {})", archive.display(), e, name))?;
            if out.len() != *size {
                return Err(format!(
                    "{}: size mismatch for entry {}",
                    archive.display(),
                    name
                ));
            }
            if crc32(&out) != *crc {
                return Err(format!(
                    "{}: invalid CRC for entry {}",
                    archive.display(),
                    name
                ));
            }
            Ok(out)
        }
        Data::Deflated64(s, l, size, crc) => {
            let (out, _) = inflate64_limit(&buf[*s..*s + *l], *size)
                .map_err(|e| format!("{}: {} (entry {})", archive.display(), e, name))?;
            if out.len() != *size {
                return Err(format!(
                    "{}: size mismatch for entry {}",
                    archive.display(),
                    name
                ));
            }
            if crc32(&out) != *crc {
                return Err(format!(
                    "{}: invalid CRC for entry {}",
                    archive.display(),
                    name
                ));
            }
            Ok(out)
        }
    }
}

pub(crate) fn join_rel(root: &Path, segs: &[String]) -> PathBuf {
    let mut p = root.to_path_buf();
    for s in segs {
        if s == ".." {
            if !p.pop() {
                p.push("..");
            }
        } else {
            p.push(s);
        }
    }
    p
}

pub(crate) fn io_err(what: &str, p: &Path, e: std::io::Error) -> String {
    format!("{} {}: {}", what, p.display(), e)
}

/// An entry produced by the 7z reader (data lives in the shared buffer at `start..start+len`).
pub(crate) struct SevenZEntry {
    pub name: String,
    pub is_dir: bool,
    #[allow(dead_code)]
    pub mode: Option<u32>,
    pub mtime: Option<SystemTime>,
    pub start: usize,
    pub len: usize,
}

pub(crate) fn extract_entries_7z(
    buf: &[u8],
    entries: Vec<SevenZEntry>,
    archive: &Path,
    root: &Path,
    opts: &ExtractOptions,
) -> Result<(), String> {
    let entries = entries
        .into_iter()
        .map(|e| Entry {
            name: e.name,
            kind: if e.is_dir { Kind::Dir } else { Kind::File },
            mode: 0,
            mtime: e.mtime,
            data: if e.is_dir {
                Data::None
            } else {
                Data::Raw(e.start, e.len)
            },
        })
        .collect();
    extract_entries(buf, entries, archive, root, opts, "7z")
}

/// A regular file whose bytes are written after the walk over the archive's entries.
struct FileJob<'a> {
    entry: &'a Entry,
    out_path: PathBuf,
}

/// Fewer files than this are written on the calling thread.
const PARALLEL_WRITE_MIN_FILES: usize = 256;

/// Whether the regular files of an archive may be written in any order: no two entries end up at
/// the same path (a later entry replaces an earlier one, and a file that meets a directory of the
/// same name is an error that depends on what came before).
fn files_can_be_written_in_parallel(
    entries: &[Entry],
    prefix_segs: &[String],
    opts: &ExtractOptions,
) -> bool {
    if entries
        .iter()
        .filter(|e| matches!(e.kind, Kind::File))
        .count()
        < PARALLEL_WRITE_MIN_FILES
    {
        return false;
    }
    // Paths are compared the way a case-insensitive filesystem would, and archives whose names
    // a filesystem might alias in other ways (non-ASCII normalization forms, Windows short names,
    // trailing dots or spaces, stream separators) are written one by one.
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(entries.len());
    let mut parents: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut file_keys: Vec<String> = Vec::new();
    for entry in entries {
        let name = opts
            .rename_files
            .get(&entry.name)
            .map_or(entry.name.as_str(), String::as_str);
        let dp = deprefix(name, prefix_segs, opts.strip_components);
        if dp.skip || dp.segs.is_empty() {
            continue;
        }
        if dp
            .segs
            .iter()
            .any(|s| !s.is_ascii() || s.contains(['~', ':', '\\']) || s.ends_with(['.', ' ']))
        {
            return false;
        }
        let key = dp.segs.join("/").to_ascii_lowercase();
        // A file whose path is also a directory on the way to another entry would make the walk
        // fail at that directory when run in order; deferred writes would not see it.
        let mut rest = key.as_str();
        while let Some(i) = rest.rfind('/') {
            rest = &rest[..i];
            if !parents.insert(rest.to_string()) {
                break;
            }
        }
        if matches!(entry.kind, Kind::File) {
            file_keys.push(key.clone());
        }
        if !seen.insert(key) {
            return false;
        }
    }
    !file_keys.iter().any(|k| parents.contains(k))
}

/// Whether the existing contents of the destination cannot make two output paths the same file:
/// no symlinks, reparse points or hard-linked files (on Windows, no files at all). Extraction can run into a directory that
/// already holds files, and a write through such an alias would race with the other path's write
/// (ordered extraction applies them one after the other). A destination holding more than
/// `MAX` entries is not scanned and counts as not plain; a fresh directory costs one `read_dir`.
fn destination_is_plain(root: &Path) -> bool {
    const MAX: usize = 10_000;
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            seen += 1;
            let Ok(md) = fs::symlink_metadata(entry.path()) else {
                return false;
            };
            if seen > MAX || md.file_type().is_symlink() {
                return false;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                // FILE_ATTRIBUTE_REPARSE_POINT: junctions and other mount points.
                if md.file_attributes() & 0x400 != 0 {
                    return false;
                }
            }
            if md.is_dir() {
                stack.push(entry.path());
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if md.nlink() > 1 {
                        return false;
                    }
                }
                // The link count of a file is not available on stable Rust for Windows, so any
                // existing file there is treated as possibly hard-linked.
                #[cfg(windows)]
                return false;
            }
        }
    }
    true
}

/// Writes one regular file the way `extract_entries` always has: contents, mode, mtime.
fn write_one_file(
    buf: &[u8],
    entry: &Entry,
    out_path: &Path,
    archive: &Path,
    noun: &str,
) -> Result<(), String> {
    let data = entry_data(buf, &entry.data, archive, &entry.name)?;
    if let Ok(md) = fs::symlink_metadata(out_path) {
        if md.is_dir() {
            return Err(format!(
                "Failed to extract {}: a directory with that name exists",
                out_path.display()
            ));
        }
    }
    fs::write(out_path, &data).map_err(|e| io_err("Failed to write", out_path, e))?;
    #[cfg(unix)]
    {
        // Bazel does not chmod 7z entries; their mode follows file creation and umask.
        if noun != "7z" {
            let mode = (entry.mode & 0o7777) | 0o400;
            fs::set_permissions(out_path, fs::Permissions::from_mode(mode))
                .map_err(|e| io_err("Failed to chmod", out_path, e))?;
        }
    }
    #[cfg(not(unix))]
    let _ = noun;
    if let Some(time) = entry.mtime {
        set_mtime(out_path, time)?;
    }
    Ok(())
}

/// Writes the deferred files, on a pool when there are enough of them. The error of the earliest
/// entry in the archive is the one returned.
fn write_file_jobs(
    buf: &[u8],
    jobs: &[FileJob<'_>],
    archive: &Path,
    noun: &str,
) -> Result<(), String> {
    if jobs.is_empty() {
        return Ok(());
    }
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .min(8);
    if threads < 2 || jobs.len() < PARALLEL_WRITE_MIN_FILES {
        for job in jobs {
            write_one_file(buf, job.entry, &job.out_path, archive, noun)?;
        }
        return Ok(());
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed_at = std::sync::atomic::AtomicUsize::new(usize::MAX);
    let first_error: std::sync::Mutex<Option<(usize, String)>> = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Files after the earliest failure are not needed.
                if i >= jobs.len() || i > failed_at.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let job = &jobs[i];
                if let Err(e) = write_one_file(buf, job.entry, &job.out_path, archive, noun) {
                    failed_at.fetch_min(i, std::sync::atomic::Ordering::Relaxed);
                    let mut slot = first_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if slot.as_ref().is_none_or(|(at, _)| i < *at) {
                        *slot = Some((i, e));
                    }
                }
            });
        }
    });
    match first_error
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        Some((_, e)) => Err(e),
        None => Ok(()),
    }
}

fn extract_entries(
    buf: &[u8],
    entries: Vec<Entry>,
    archive: &Path,
    root: &Path,
    opts: &ExtractOptions,
    noun: &str, // "tar" / "zip"
) -> Result<(), String> {
    let prefix_segs = normalize(opts.strip_prefix.as_deref().unwrap_or(""));
    let mut found_prefix = false;
    let mut available: BTreeSet<String> = BTreeSet::new();
    fs::create_dir_all(root).map_err(|e| io_err("Failed to create directory", root, e))?;

    let mut symlinks: Vec<(PathBuf, String)> = Vec::new();
    let mut hardlinks: Vec<(PathBuf, PathBuf, String)> = Vec::new();
    #[cfg(not(unix))]
    let mut windows_pending: Vec<(PathBuf, String)> = Vec::new();

    // Files are written by a pool once the directory tree and every other entry kind has been
    // handled in archive order (see `write_file_jobs`). That is only done when no two entries
    // share an output path, so the order of writes cannot matter; otherwise each file is written
    // right where it is met, as before.
    let defer_files = files_can_be_written_in_parallel(&entries, &prefix_segs, opts)
        && destination_is_plain(root);
    let mut file_jobs: Vec<FileJob<'_>> = Vec::new();
    let mut made_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    let walk: Result<(), String> = (|| {
        for entry in &entries {
            let name = opts
                .rename_files
                .get(&entry.name)
                .cloned()
                .unwrap_or_else(|| entry.name.clone());
            let dp = deprefix(&name, &prefix_segs, opts.strip_components);
            found_prefix = found_prefix || dp.found;
            if !prefix_segs.is_empty() && !found_prefix {
                let full = normalize(&name);
                if full.len() > 1 {
                    available.insert(full[0].clone());
                }
            }
            let rel = dp.segs;
            if dp.skip || rel.is_empty() {
                continue;
            }
            let out_path = join_rel(root, &rel);
            if let Some(parent) = out_path.parent() {
                // Only with deferred writes: a directory made here is not looked at again.
                if !defer_files || !made_dirs.contains(parent) {
                    fs::create_dir_all(parent)
                        .map_err(|e| io_err("Failed to create directory", parent, e))?;
                    if defer_files {
                        made_dirs.insert(parent.to_path_buf());
                    }
                }
            }
            match &entry.kind {
                Kind::Dir => {
                    fs::create_dir_all(&out_path)
                        .map_err(|e| io_err("Failed to create directory", &out_path, e))?;
                    if defer_files {
                        made_dirs.insert(out_path);
                    }
                }
                Kind::File if defer_files => {
                    file_jobs.push(FileJob { entry, out_path });
                }
                Kind::File => {
                    let data = entry_data(buf, &entry.data, archive, &entry.name)?;
                    if let Ok(md) = fs::symlink_metadata(&out_path) {
                        if md.is_dir() {
                            return Err(format!(
                                "Failed to extract {}: a directory with that name exists",
                                out_path.display()
                            ));
                        }
                    }
                    fs::write(&out_path, &data)
                        .map_err(|e| io_err("Failed to write", &out_path, e))?;
                    #[cfg(unix)]
                    {
                        // Bazel does not chmod 7z entries; their mode follows file creation and umask.
                        if noun != "7z" {
                            let mode = (entry.mode & 0o7777) | 0o400;
                            fs::set_permissions(&out_path, fs::Permissions::from_mode(mode))
                                .map_err(|e| io_err("Failed to chmod", &out_path, e))?;
                        }
                    }
                    if let Some(time) = entry.mtime {
                        set_mtime(&out_path, time)?;
                    }
                }
                Kind::Symlink(target) => {
                    let is_abs = target.starts_with('/');
                    let final_target = if is_abs {
                        if !opts.allow_absolute {
                            return Err(format!(
                            "Failed to extract {}: absolute symlink targets are not allowed ({})",
                            rel.join("/"),
                            target
                        ));
                        }
                        maybe_deprefix_symlink(target, &prefix_segs, opts.strip_components, root)
                    } else {
                        let rewritten = maybe_deprefix_symlink(
                            target,
                            &prefix_segs,
                            opts.strip_components,
                            root,
                        );
                        if noun == "zip" {
                            // check for escaping the extraction root for zip archives
                            let mut depth = rel.len() as i64 - 1;
                            for seg in rewritten.split('/') {
                                match seg {
                                    "" | "." => {}
                                    ".." => {
                                        depth -= 1;
                                        if depth < 0 {
                                            return Err(format!(
                                            "Zip entries cannot refer to files outside of their directory: {} has a symlink {} pointing to {}",
                                            archive.display(),
                                            rel.join("/"),
                                            target
                                        ));
                                        }
                                    }
                                    _ => depth += 1,
                                }
                            }
                        }
                        rewritten
                    };
                    symlinks.push((out_path, final_target));
                }
                Kind::Hardlink(target) => {
                    let tdp = deprefix(target, &prefix_segs, 0);
                    if tdp.segs.first().map(|s| s == "..").unwrap_or(false) {
                        return Err(format!(
                        "Tar entries cannot refer to files outside of their directory: {} has a link {} pointing to {}",
                        archive.display(),
                        entry.name,
                        target
                    ));
                    }
                    let resolved = join_rel(root, &tdp.segs);
                    if resolved == out_path {
                        continue;
                    }
                    hardlinks.push((out_path, resolved, target.clone()));
                }
            }
        }
        Ok(())
    })();

    // Every file met before a failing entry is written before that failure is reported, as when
    // the files are written one by one.
    write_file_jobs(buf, &file_jobs, archive, noun)?;
    walk?;

    if !prefix_segs.is_empty() && !found_prefix {
        return Err(prefix_not_found(
            opts.strip_prefix.as_deref().unwrap_or(""),
            &available,
        ));
    }
    if opts.strip_prefix.is_some() && prefix_segs.is_empty() && entries.is_empty() {
        return Err(prefix_not_found(
            opts.strip_prefix.as_deref().unwrap_or(""),
            &available,
        ));
    }

    for (link, target, raw) in hardlinks {
        if fs::symlink_metadata(&link).is_ok() {
            let _ = fs::remove_file(&link);
        }
        if !target.exists() {
            return Err(format!(
                "Failed to extract hard link {} -> {}: target not found in archive",
                link.display(),
                raw
            ));
        }
        if fs::hard_link(&target, &link).is_err() {
            fs::copy(&target, &link)
                .map_err(|e| io_err("Failed to copy hard link target to", &link, e))?;
        }
    }
    for (link, target) in symlinks {
        if let Ok(md) = fs::symlink_metadata(&link) {
            if md.is_dir() {
                if fs::remove_dir(&link).is_err() {
                    return Err(format!(
                        "Failed to create symlink {}: a directory with that name exists",
                        link.display()
                    ));
                }
            } else {
                let _ = fs::remove_file(&link);
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link)
            .map_err(|e| io_err("Failed to create symlink", &link, e))?;
        #[cfg(not(unix))]
        windows_pending.push((link, target));
    }
    #[cfg(not(unix))]
    materialize_symlinks_as_copies(root, windows_pending);
    let _ = archive;
    Ok(())
}

/// Windows cannot create symlinks without a privilege, and silently dropping them loses files
/// that archives such as the LLVM toolchain rely on (`bin/llvm-cov.exe` -> `llvm.exe`). Make each
/// link a copy of its target instead.
///
/// Only targets that resolve to a path strictly inside `root` and outside the link itself are
/// copied: absolute or drive-relative targets, targets that climb out of `root`, and targets that
/// are the link's own directory or one of its ancestors are skipped. A link to another link is
/// retried until its target exists, and a directory is not copied while links inside it are still
/// pending, so the copy sees the finished tree. Links whose target is missing are left out, as a
/// dangling symlink would be unusable anyway.
#[cfg(any(not(unix), test))]
fn materialize_symlinks_as_copies(root: &Path, mut pending: Vec<(PathBuf, String)>) {
    use std::path::Component;

    fn lexical(p: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for c in p.components() {
            match c {
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                other => out.push(other.as_os_str()),
            }
        }
        out
    }
    fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
        if src.is_dir() {
            fs::create_dir_all(dst)?;
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
            }
            Ok(())
        } else {
            fs::copy(src, dst).map(|_| ())
        }
    }

    // Windows paths are case-insensitive, so compare them lowercased there.
    fn clean(p: &Path) -> PathBuf {
        let p = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        lexical(&p)
    }
    fn norm(p: &Path) -> PathBuf {
        let p = clean(p);
        if cfg!(windows) {
            PathBuf::from(p.to_string_lossy().to_lowercase())
        } else {
            p
        }
    }

    let root_key = norm(root);
    // Resolve every link's source up front; unsafe ones are dropped for good. Absolute targets
    // (the extractor rewrites absolute symlink targets to paths under `root`) are fine as long as
    // they land inside `root`; `join` lets an absolute target replace the link's directory.
    let mut resolved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (link, target) in pending.drain(..) {
        let Some(parent) = link.parent() else {
            continue;
        };
        // Use the lexically cleaned source for every later filesystem access too, so a `..`
        // cannot resolve through an existing reparse point to somewhere outside `root`.
        let src = clean(&parent.join(Path::new(&target)));
        let (src_key, link_key) = (norm(&src), norm(&link));
        if src_key == root_key
            || !src_key.starts_with(&root_key)
            || link_key.starts_with(&src_key)
            || src_key.starts_with(&link_key)
        {
            continue;
        }
        resolved.push((link, src));
    }

    let mut force = false;
    loop {
        let before = resolved.len();
        let snapshot: Vec<PathBuf> = resolved.iter().map(|(l, _)| norm(l)).collect();
        resolved.retain(|(link, src)| {
            if !src.exists() {
                return true;
            }
            let (link_key, src_key) = (norm(link), norm(src));
            if !force
                && src.is_dir()
                && snapshot
                    .iter()
                    .any(|l| *l != link_key && l.starts_with(&src_key))
            {
                return true;
            }
            if let Some(parent) = link.parent() {
                let _ = fs::create_dir_all(parent);
            }
            // A failed copy leaves the link out, the same as before this fallback existed.
            let _ = copy_tree(src, link);
            false
        });
        if resolved.is_empty() {
            return;
        }
        if resolved.len() == before {
            if force {
                return;
            }
            force = true;
        } else {
            force = false;
        }
    }
}

// ===========================================================================
// Tar
// ===========================================================================

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    b[..end].iter().map(|&c| c as char).collect()
}

fn parse_octal(b: &[u8]) -> Result<u64, String> {
    if !b.is_empty() && b[0] & 0x80 != 0 {
        // GNU base-256
        let mut v: u64 = (b[0] & 0x7f) as u64;
        for &x in &b[1..] {
            v = v.checked_mul(256).ok_or("tar number too large")? | x as u64;
        }
        return Ok(v);
    }
    let s: Vec<u8> = b.iter().copied().take_while(|&c| c != 0).collect();
    let s = String::from_utf8_lossy(&s).trim().to_string();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(&s, 8).map_err(|_| format!("Invalid number in tar header: '{}'", s))
}

fn tar_time(b: &[u8]) -> Result<SystemTime, String> {
    let seconds = if b.first() == Some(&0xff) {
        let mut value = -1i128;
        for &byte in &b[1..] {
            value = value
                .checked_mul(256)
                .and_then(|n| n.checked_add(i128::from(byte)))
                .ok_or("Tar timestamp is out of range")?;
        }
        i64::try_from(value).map_err(|_| "Tar timestamp is out of range")?
    } else {
        i64::try_from(parse_octal(b)?).map_err(|_| "Tar timestamp is out of range")?
    };
    unix_time(seconds)
}

fn parse_pax(data: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut m = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let sp = data[pos..]
            .iter()
            .position(|&c| c == b' ')
            .ok_or("Invalid pax header record")?;
        let len: usize = std::str::from_utf8(&data[pos..pos + sp])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or("Invalid pax header record length")?;
        let end = pos
            .checked_add(len)
            .filter(|&end| end <= data.len())
            .ok_or("Invalid pax header record length")?;
        if len <= sp + 1 {
            return Err("Invalid pax header record length".to_string());
        }
        let rec = &data[pos + sp + 1..end];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&c| c == b'=') {
            m.push((
                String::from_utf8_lossy(&rec[..eq]).to_string(),
                String::from_utf8_lossy(&rec[eq + 1..]).to_string(),
            ));
        }
        pos = end;
    }
    Ok(m)
}

fn sparse_number(s: &str) -> Result<usize, String> {
    s.parse()
        .map_err(|_| "Invalid GNU sparse number".to_string())
}

fn pax_sparse_map(value: &str) -> Result<Vec<(usize, usize)>, String> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let numbers: Vec<usize> = value
        .split(',')
        .map(sparse_number)
        .collect::<Result<_, _>>()?;
    if !numbers.len().is_multiple_of(2) {
        return Err("Invalid GNU sparse map".into());
    }
    Ok(numbers
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (p[0], p[1]))
        .collect())
}

fn pax_sparse_data_map(data: &[u8]) -> Result<(usize, Vec<(usize, usize)>), String> {
    let mut pos = 0usize;
    let mut number = || -> Result<usize, String> {
        let end = data[pos..]
            .iter()
            .position(|b| *b == b'\n')
            .and_then(|n| pos.checked_add(n))
            .ok_or("Invalid GNU sparse data map")?;
        let value =
            std::str::from_utf8(&data[pos..end]).map_err(|_| "Invalid GNU sparse data map")?;
        pos = end + 1;
        sparse_number(value)
    };
    let count = number()?;
    if count > data.len() / 4 {
        return Err("Invalid GNU sparse data map".into());
    }
    let mut chunks = Vec::with_capacity(count);
    for _ in 0..count {
        chunks.push((number()?, number()?));
    }
    let padded = pos.checked_add(511).ok_or("Invalid GNU sparse data map")? / 512 * 512;
    if padded > data.len() {
        return Err("Invalid GNU sparse data map".into());
    }
    Ok((padded, chunks))
}

fn parse_tar(buf: &[u8]) -> Result<Vec<Entry>, String> {
    parse_tar_ex(buf).map(|(e, _)| e)
}

/// Like [`parse_tar`], also reporting the offset of the first end-of-archive (zero) record, if reached.
fn parse_tar_ex(buf: &[u8]) -> Result<(Vec<Entry>, Option<usize>), String> {
    let mut eof_at = None;
    let mut pending_x = false;
    let mut entries = Vec::new();
    let mut pos = 0usize;
    let mut global_pax: BTreeMap<String, String> = BTreeMap::new();
    let mut pax: BTreeMap<String, String> = BTreeMap::new();
    let mut pax_sparse = Vec::new();
    let mut sparse_offset = None;
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    while pos + 512 <= buf.len() {
        let hdr = &buf[pos..pos + 512];
        if hdr.iter().all(|&b| b == 0) {
            eof_at = Some(pos);
            break;
        }
        // checksum
        let stored = parse_octal(&hdr[148..156])?;
        let mut sum: u64 = 0;
        for (i, &b) in hdr.iter().enumerate() {
            sum += if (148..156).contains(&i) {
                b' ' as u64
            } else {
                b as u64
            };
        }
        // commons-compress' TarArchiveInputStream does not verify the header checksum (only number fields).
        let _ = (sum, stored);
        let mut name = cstr(&hdr[0..100]);
        let mode = parse_octal(&hdr[100..108])? as u32;
        let mtime = tar_time(&hdr[136..148])?;
        let mut size = usize::try_from(parse_octal(&hdr[124..136])?)
            .map_err(|_| "Tar entry size is out of range")?;
        let typeflag = hdr[156];
        let mut link = cstr(&hdr[157..257]);
        if &hdr[257..263] == b"ustar\0" {
            let p = cstr(&hdr[345..500]);
            if !p.is_empty() {
                name = format!("{}/{}", p, name);
            }
        }
        if !matches!(typeflag, b'x' | b'X' | b'g' | b'L' | b'K') {
            if let Some(s) = pax.get("size").or_else(|| global_pax.get("size")) {
                if !s.is_empty() {
                    if let Ok(v) = s.parse() {
                        size = v;
                    }
                }
            }
        }
        let mut cur = pos + 512;
        let mut sparse_meta: Option<(usize, Vec<(usize, usize)>)> = None;
        if typeflag == b'S' {
            let mut chunks = Vec::new();
            for i in 0..4 {
                let base = 386 + i * 24;
                let off = usize::try_from(parse_octal(&hdr[base..base + 12])?)
                    .map_err(|_| "GNU sparse offset is out of range")?;
                let num = usize::try_from(parse_octal(&hdr[base + 12..base + 24])?)
                    .map_err(|_| "GNU sparse length is out of range")?;
                if off > 0 || num > 0 {
                    chunks.push((off, num));
                }
            }
            let mut is_extended = hdr[482] != 0 && hdr[482] != b'0';
            let realsize = usize::try_from(parse_octal(&hdr[483..495])?)
                .map_err(|_| "GNU sparse size is out of range")?;
            while is_extended {
                if cur + 512 > buf.len() {
                    return Err("Unexpected end of tar archive".to_string());
                }
                let ext = &buf[cur..cur + 512];
                cur += 512;
                for i in 0..21 {
                    let base = i * 24;
                    let off = usize::try_from(parse_octal(&ext[base..base + 12])?)
                        .map_err(|_| "GNU sparse offset is out of range")?;
                    let num = usize::try_from(parse_octal(&ext[base + 12..base + 24])?)
                        .map_err(|_| "GNU sparse length is out of range")?;
                    if off > 0 || num > 0 {
                        chunks.push((off, num));
                    }
                }
                is_extended = ext[504] != 0 && ext[504] != b'0';
            }
            sparse_meta = Some((realsize, chunks));
        }
        let data_start = cur;
        let data_end = data_start
            .checked_add(size)
            .filter(|&e| e <= buf.len())
            .ok_or("Unexpected end of tar archive")?;
        pos = size
            .checked_add(511)
            .map(|n| n / 512 * 512)
            .and_then(|n| data_start.checked_add(n))
            .ok_or("Tar entry size is out of range")?;
        match typeflag {
            b'x' | b'X' => {
                for (k, v) in parse_pax(&buf[data_start..data_end])? {
                    if k == "GNU.sparse.offset" {
                        if sparse_offset.replace(sparse_number(&v)?).is_some() {
                            return Err("GNU sparse offset without numbytes".into());
                        }
                    } else if k == "GNU.sparse.numbytes" {
                        let offset = sparse_offset
                            .take()
                            .ok_or("GNU sparse numbytes without offset")?;
                        pax_sparse.push((offset, sparse_number(&v)?));
                    }
                    pax.insert(k, v);
                }
                pending_x = true;
                continue;
            }
            b'g' => {
                for (k, v) in parse_pax(&buf[data_start..data_end])? {
                    if v.is_empty() {
                        global_pax.remove(&k);
                    } else {
                        global_pax.insert(k, v);
                    }
                }
                continue;
            }
            b'L' => {
                long_name = Some(cstr(&buf[data_start..data_end]));
                continue;
            }
            b'K' => {
                long_link = Some(cstr(&buf[data_start..data_end]));
                continue;
            }
            _ => {}
        }
        pending_x = false;
        if let Some(n) = long_name.take() {
            name = n;
        }
        if let Some(l) = long_link.take() {
            link = l;
        }
        // A name from a PAX `path` record is UTF-8; USTAR/GNU names are decoded with Bazel's marked latin-1
        // charset, so commons-compress' `isDirectory()` (name ends with "/") only holds for PAX names.
        let mut name_is_pax = false;
        let effective_path = match pax.get("path") {
            Some(p) if p.is_empty() => None,
            Some(p) => Some(p),
            None => global_pax.get("path").filter(|p| !p.is_empty()),
        };
        if let Some(p) = effective_path {
            name = p.clone();
            name_is_pax = true;
        }
        let effective_link = match pax.get("linkpath") {
            Some(l) if l.is_empty() => None,
            Some(l) => Some(l),
            None => global_pax.get("linkpath").filter(|l| !l.is_empty()),
        };
        if let Some(l) = effective_link {
            link = l.clone();
        }
        let mut sparse_start = data_start;
        let mut sparse_size = size;
        let get_pax = |key| {
            pax.get(key)
                .or_else(|| global_pax.get(key))
                .filter(|v| !v.is_empty())
        };
        if let Some(sparse_name) = get_pax("GNU.sparse.name") {
            name = sparse_name.clone();
        }
        let sparse_realsize = get_pax("GNU.sparse.realsize").or_else(|| get_pax("GNU.sparse.size"));
        if sparse_realsize.is_none()
            && pax
                .keys()
                .chain(global_pax.keys())
                .any(|key| key.starts_with("GNU.sparse."))
        {
            return Err("GNU sparse entry has no expanded size".into());
        }
        if let Some(real) = sparse_realsize {
            let realsize = sparse_number(real)?;
            if let Some(major) = get_pax("GNU.sparse.major") {
                let minor = get_pax("GNU.sparse.minor")
                    .map(String::as_str)
                    .unwrap_or("0");
                if !matches!((major.as_str(), minor), ("0", "0" | "1") | ("1", "0")) {
                    return Err(format!("Unsupported GNU sparse version {major}.{minor}"));
                }
            }
            let chunks = if get_pax("GNU.sparse.major").is_some_and(|s| s == "1") {
                let (map_size, chunks) = pax_sparse_data_map(&buf[data_start..data_end])?;
                sparse_start += map_size;
                sparse_size -= map_size;
                chunks
            } else if let Some(map) = get_pax("GNU.sparse.map") {
                pax_sparse_map(map)?
            } else {
                if sparse_offset.is_some() {
                    return Err("GNU sparse offset without numbytes".into());
                }
                std::mem::take(&mut pax_sparse)
            };
            if let Some(count) = get_pax("GNU.sparse.numblocks") {
                if sparse_number(count)? != chunks.len() {
                    return Err("Invalid GNU sparse block count".into());
                }
            }
            sparse_meta = Some((realsize, chunks));
        }
        let mtime = match pax.get("mtime").or_else(|| global_pax.get("mtime")) {
            Some(value) if !value.is_empty() => pax_time(value)?,
            _ => mtime,
        };
        pax.clear();
        pax_sparse.clear();
        sparse_offset = None;
        let kind = match typeflag {
            0 | b'0' | b'7' => {
                if name_is_pax && name.ends_with('/') {
                    Kind::Dir
                } else {
                    Kind::File
                }
            }
            b'S' => Kind::File,
            b'5' => Kind::Dir,
            b'2' => Kind::Symlink(link),
            b'1' => Kind::Hardlink(link),
            b'3' | b'4' | b'6' => Kind::File, // char, block, fifo: real bazel creates empty regular files
            _ => continue,
        };
        let data = if matches!(kind, Kind::File) {
            if matches!(typeflag, b'3' | b'4' | b'6') {
                Data::None
            } else if let Some((realsize, chunks)) = sparse_meta {
                Data::Sparse {
                    data_start: sparse_start,
                    stored_size: sparse_size,
                    realsize,
                    chunks,
                }
            } else {
                Data::Raw(data_start, size)
            }
        } else {
            Data::None
        };
        entries.push(Entry {
            name,
            kind,
            mode,
            mtime: Some(mtime),
            data,
        });
    }
    if pending_x {
        return Err(
            "premature end of tar archive. Didn't find any entry after PAX header.".to_string(),
        );
    }
    Ok((entries, eof_at))
}

/// Emulates Bazel's streaming decompressor + `TarArchiveInputStream`: a codec error that happens after
/// everything the tar reader consumes (entries, end-of-archive records and the rest of the last 10240-byte
/// block) was already decoded is never observed, so the decoded prefix is used as the tar stream.
fn tar_stream_or_error(res: Result<Vec<u8>, String>) -> Result<Vec<u8>, String> {
    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            let Some(mut p) = crate::codecs::take_partial() else {
                return Err(e);
            };
            // Errors raised while finishing a stream (checksum / trailing garbage) are thrown by the very
            // `read` call that would have returned the last 512-byte tar record, so that record is lost.
            let eager_end = [
                "Gzip CRC32",
                "Gzip ISIZE",
                "Garbage after",
                "bzip2 block CRC",
                "bzip2 stream CRC",
                "XZ block CRC",
                "XZ block SHA",
                "Zstd content checksum mismatch",
            ]
            .iter()
            .any(|m| e.starts_with(m));
            if eager_end {
                let keep = p.len().saturating_sub(1) / 512 * 512;
                p.truncate(keep);
            }
            match parse_tar_ex(&p) {
                Ok((_, Some(eof))) => {
                    let end = eof + 1024;
                    let consumed = end.div_ceil(10240) * 10240;
                    if consumed <= p.len() {
                        Ok(p)
                    } else {
                        Err(e)
                    }
                }
                Ok((_, None)) => Err(e),
                Err(te)
                    if te == "Unexpected end of tar archive"
                        || te.starts_with("premature end of tar archive") =>
                {
                    Err(e)
                }
                Err(_) => Ok(p),
            }
        }
    }
}

fn extract_tar(
    buf: &[u8],
    archive: &Path,
    root: &Path,
    opts: &ExtractOptions,
) -> Result<(), String> {
    let entries = parse_tar(buf)?;
    extract_entries(buf, entries, archive, root, opts, "tar")
}

// ===========================================================================
// Zip
// ===========================================================================

fn u16le(b: &[u8], o: usize) -> Result<u16, String> {
    b.get(o..o + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| "Truncated zip file".to_string())
}
fn u32le(b: &[u8], o: usize) -> Result<u32, String> {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "Truncated zip file".to_string())
}
fn u64le(b: &[u8], o: usize) -> Result<u64, String> {
    b.get(o..o + 8)
        .map(|s| {
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            u64::from_le_bytes(a)
        })
        .ok_or_else(|| "Truncated zip file".to_string())
}

/// Java's `ZipReader.findEndOfCentralDirectoryRecord`: scans backwards for an EOCD signature whose comment length
/// matches the number of bytes remaining in the file.
fn find_zip_eocd(buf: &[u8]) -> Option<usize> {
    if buf.len() < 22 {
        return None;
    }
    let mut i = buf.len() - 22;
    loop {
        if buf[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let clen = u16::from_le_bytes([buf[i + 20], buf[i + 21]]) as usize;
            if i + 22 + clen == buf.len() {
                return Some(i);
            }
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn parse_zip(buf: &[u8], archive: &Path) -> Result<Vec<Entry>, String> {
    let base = archive
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let malformed = || {
        format!("Zip file '{base}' is malformed. It does not contain an end of central directory record.")
    };
    let eocd = find_zip_eocd(buf).ok_or_else(malformed)?;
    let disk_num = u16le(buf, eocd + 4)?;
    let cd_disk = u16le(buf, eocd + 6)?;
    let disk_entries = u16le(buf, eocd + 8)?;
    let mut total = u16le(buf, eocd + 10)? as u64;
    let mut cd_size = u32le(buf, eocd + 12)? as u64;
    let mut cd_off = u32le(buf, eocd + 16)? as u64;
    let mut zip64 = false;
    let maybe_zip64 = disk_num == 0xFFFF
        || cd_disk == 0xFFFF
        || disk_entries == 0xFFFF
        || total == 0xFFFF
        || cd_size == 0xFFFF_FFFF
        || cd_off == 0xFFFF_FFFF;
    if maybe_zip64 && eocd >= 20 && buf[eocd - 20..eocd - 16] == [0x50, 0x4b, 0x06, 0x07] {
        if let Ok(z64_u64) = u64le(buf, eocd - 20 + 8) {
            if let Ok(z64) = usize::try_from(z64_u64) {
                if z64.checked_add(56).is_some_and(|end| end <= buf.len())
                    && buf.get(z64..z64 + 4) == Some(&[0x50, 0x4b, 0x06, 0x06])
                {
                    total = u64le(buf, z64 + 32)?;
                    cd_size = u64le(buf, z64 + 40)?;
                    cd_off = u64le(buf, z64 + 48)?;
                    zip64 = true;
                }
            }
        }
    }
    // Java: unless Zip64, trust `eocd - cdSize` when its low 32 bits match the recorded offset and then read
    // headers until `cdSize` bytes were consumed; otherwise read the recorded number of entries.
    let computed = eocd as i64 - cd_size as i64;
    let (mut pos, by_size) = if !zip64 && computed >= 0 && (computed as u32) == (cd_off as u32) {
        (computed as usize, true)
    } else {
        (cd_off as usize, false)
    };
    let start_pos = pos;
    let eof_err =
        || "Unexpected end of file while reading Central Directory File Header.".to_string();
    let mut entries: Vec<Entry> = Vec::new();
    let mut entry_positions = BTreeMap::new();
    let mut n = 0u64;
    loop {
        if by_size {
            if ((pos - start_pos) as u64) >= cd_size {
                break;
            }
        } else if n >= total {
            break;
        }
        n += 1;
        let fixed = buf.get(pos..pos + 46).ok_or_else(eof_err)?;
        if fixed[0..4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(
                "Malformed Central Directory File Header; does not start with 02014b50".to_string(),
            );
        }
        let made_by = u16le(buf, pos + 4)?;
        let flags = u16le(buf, pos + 8)?;
        let method = u16le(buf, pos + 10)?;
        let mtime = zip_time(u16le(buf, pos + 14)?, u16le(buf, pos + 12)?)?;
        let mut csize = u32le(buf, pos + 20)? as u64;
        let mut usize_ = u32le(buf, pos + 24)? as u64;
        let nlen = u16le(buf, pos + 28)? as usize;
        let elen = u16le(buf, pos + 30)? as usize;
        let clen = u16le(buf, pos + 32)? as usize;
        let eattr = u32le(buf, pos + 38)?;
        let mut lho = u32le(buf, pos + 42)? as u64;
        let name_bytes = buf.get(pos + 46..pos + 46 + nlen).ok_or_else(eof_err)?;
        let extra = buf
            .get(pos + 46 + nlen..pos + 46 + nlen + elen)
            .ok_or_else(eof_err)?;
        buf.get(pos + 46 + nlen + elen..pos + 46 + nlen + elen + clen)
            .ok_or_else(eof_err)?;
        let name = String::from_utf8_lossy(name_bytes).to_string();
        pos += 46 + nlen + elen + clen;
        if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || lho == 0xFFFF_FFFF {
            let mut e = 0;
            while e + 4 <= extra.len() {
                let id = u16le(extra, e)?;
                let sz = u16le(extra, e + 2)? as usize;
                if id == 1 {
                    let mut p = e + 4;
                    if usize_ == 0xFFFF_FFFF {
                        usize_ = u64le(extra, p)?;
                        p += 8;
                    }
                    if csize == 0xFFFF_FFFF {
                        csize = u64le(extra, p)?;
                        p += 8;
                    }
                    if lho == 0xFFFF_FFFF {
                        lho = u64le(extra, p)?;
                    }
                }
                e += 4 + sz;
            }
        }
        if flags & 1 != 0 {
            // Java's ZipReader does not look at the encryption flag; the (garbage) data is inflated as-is.
        }
        let _ = csize;

        // permissions (Bazel ZipDecompressor.getPermissions: high 16 bits of external attributes
        // are interpreted as a Unix mode regardless of central-directory host OS).
        let _ = made_by;
        let mut perm = eattr >> 16;
        let is_dir_name = name.ends_with('/');
        let mut kind = Kind::File;
        if is_dir_name {
            kind = Kind::Dir;
            perm = 0o755;
        } else if perm != 0 {
            match perm & 0o170000 {
                0o040000 => kind = Kind::Dir,
                0o120000 => kind = Kind::Symlink(String::new()),
                _ => {}
            }
        } else {
            perm = 0o755;
            if eattr & 0x10 != 0 {
                kind = Kind::Dir;
            }
        }
        let data = Data::Zip(lho as usize, usize_ as usize, method, base.clone());
        let entry = Entry {
            name,
            kind,
            mode: perm,
            mtime: Some(mtime),
            data,
        };
        if let Some(&index) = entry_positions.get(&entry.name) {
            entries[index] = entry;
        } else {
            entry_positions.insert(entry.name.clone(), entries.len());
            entries.push(entry);
        }
    }
    for entry in &mut entries {
        if matches!(entry.kind, Kind::Symlink(_)) {
            let target = entry_data(buf, &entry.data, archive, &entry.name)?;
            if target.len() > 4096 {
                return Err(format!(
                    "Symlink target of zip entry {} is too long",
                    entry.name
                ));
            }
            entry.kind = Kind::Symlink(if target.is_empty() {
                ".".to_string()
            } else {
                String::from_utf8_lossy(&target).to_string()
            });
        }
    }
    Ok(entries)
}

/// Reads one zip entry the way Java's `ZipEntryInputStream` does: no CRC or size verification, the inflater is
/// not bounded by the compressed size, and only `size` bytes are ever requested.
fn zip_entry_bytes(
    buf: &[u8],
    lho: usize,
    size: usize,
    method: u16,
    base: &str,
) -> Result<Vec<u8>, String> {
    let sig_ok = buf.get(lho..lho + 4) == Some(&[0x50, 0x4b, 0x03, 0x04]);
    if !sig_ok || buf.len() < lho + 30 {
        return Err(format!(
            "The file '{base}' is not a correctly formatted zip file: Expected a File Header at file offset {lho}, but was not present."
        ));
    }
    let lname = u16le(buf, lho + 26)? as usize;
    let lextra = u16le(buf, lho + 28)? as usize;
    let start = (lho + 30 + lname + lextra).min(buf.len());
    if size == 0 {
        return Ok(Vec::new());
    }
    match method {
        8 | 9 => {
            let r = if method == 8 {
                inflate_limit(&buf[start..], size)
            } else {
                inflate64_limit(&buf[start..], size)
            };
            match r {
                Ok((out, _)) => Ok(out),
                Err(e) if e == "Deflate output exceeds size limit" => {
                    let mut p = crate::codecs::take_partial().unwrap_or_default();
                    p.truncate(size);
                    Ok(p)
                }
                Err(e) => Err(java_zlib_message(&e)),
            }
        }
        _ => Ok(buf[start..(start.saturating_add(size)).min(buf.len())].to_vec()),
    }
}

fn java_zlib_message(e: &str) -> String {
    match e {
        "Unexpected end of deflate stream" => "Unexpected end of ZLIB input stream".to_string(),
        "Invalid deflate stream: distance too far back" => {
            "invalid distance too far back".to_string()
        }
        "Invalid deflate stream: stored block length mismatch" => {
            "invalid stored block lengths".to_string()
        }
        "Invalid deflate stream: bad block type" => "invalid block type".to_string(),
        "Invalid deflate stream: bad distance code" => "invalid distance code".to_string(),
        "Invalid deflate stream: bad length code" => "invalid literal/length code".to_string(),
        "Invalid deflate stream: too many length or distance codes" => {
            "too many length or distance symbols".to_string()
        }
        "Invalid deflate stream: repeat with no previous length" => {
            "invalid bit length repeat".to_string()
        }
        "Invalid deflate stream: too many code lengths" => "invalid bit length repeat".to_string(),
        "Invalid deflate stream: missing end-of-block code" => {
            "invalid code -- missing end-of-block".to_string()
        }
        "Invalid deflate stream: oversubscribed Huffman code" => {
            "invalid code lengths set".to_string()
        }
        other => other.to_string(),
    }
}

fn extract_zip(
    buf: &[u8],
    archive: &Path,
    root: &Path,
    opts: &ExtractOptions,
) -> Result<(), String> {
    let entries = parse_zip(buf, archive)?;
    extract_entries(buf, entries, archive, root, opts, "zip")
}

// ===========================================================================
// Ar
// ===========================================================================

fn extract_ar(
    buf: &[u8],
    _archive: &Path,
    root: &Path,
    opts: &ExtractOptions,
) -> Result<(), String> {
    // commons-compress ArArchiveInputStream
    if buf.len() < 8 {
        return Err(format!(
            "Failed to read header. Occurred at byte: {}",
            buf.len()
        ));
    }
    if &buf[..8] != b"!<arch>\n" {
        let ascii: String = buf[..8]
            .iter()
            .map(|&b| if b < 0x80 { b as char } else { '?' })
            .collect();
        return Err(format!("Invalid header {ascii}"));
    }
    let mut pos = 8;
    let mut gnu_names: Vec<u8> = Vec::new();
    fs::create_dir_all(root).map_err(|e| io_err("Failed to create directory", root, e))?;
    loop {
        if pos % 2 != 0 {
            if pos >= buf.len() {
                break;
            }
            pos += 1;
        }
        if pos >= buf.len() {
            break;
        }
        if buf.len() - pos < 58 {
            return Err("Truncated ar archive".to_string());
        }
        if buf.len() - pos < 60 {
            return Err(format!(
                "Failed to read entry trailer. Occurred at byte: {}",
                buf.len()
            ));
        }
        if &buf[pos + 58..pos + 60] != b"`\n" {
            return Err(format!(
                "Invalid entry trailer. not read the content? Occurred at byte: {}",
                pos + 60
            ));
        }
        let h = &buf[pos..pos + 60];
        let field = |a: usize, b: usize| String::from_utf8_lossy(&h[a..b]).trim().to_string();
        let mut name = field(0, 16);
        let ar_num = |a: usize, b: usize, radix: u32, ty: &str| -> Result<i64, String> {
            let t: String = h[a..b]
                .iter()
                .map(|&c| if c < 0x80 { c as char } else { '?' })
                .collect();
            let t = t.trim_matches(|c: char| c <= ' ');
            if t.is_empty() {
                return Ok(0);
            }
            i64::from_str_radix(t, radix)
                .map_err(|_| format!("Unable to parse {ty} from string value: {t}"))
        };
        let mtime = ar_num(16, 28, 10, "long")?;
        ar_num(28, 34, 10, "int")?;
        ar_num(34, 40, 10, "int")?;
        let mode = ar_num(40, 48, 8, "int")? as u32;
        let mut size: usize = ar_num(48, 58, 10, "long")?.max(0) as usize;
        let mut dstart = pos + 60;
        // A truncated data section is silently cut short (the reader just hits end of file).
        let size_full = size;
        if dstart + size > buf.len() {
            size = buf.len().saturating_sub(dstart);
        }
        pos = dstart + size_full;
        if name == "//" {
            gnu_names = buf[dstart..dstart + size].to_vec();
            continue;
        }
        if name == "/" || name == "/SYM64/" || name.starts_with("__.SYMDEF") {
            continue;
        }
        if let Some(n) = name.strip_prefix("#1/") {
            let n: usize = n
                .trim()
                .parse()
                .map_err(|_| format!("For input string: \"{}\"", n.trim()))?;
            if dstart + n > buf.len() {
                return Err("null".to_string());
            }
            if n > size {
                return Err("Invalid BSD ar name length".to_string());
            }
            name = cstr(&buf[dstart..dstart + n]);
            if name.starts_with("__.SYMDEF") {
                // Bazel fails on BSD symbol-table members ("__.SYMDEF SORTED")
                return Err("Invalid file path".to_string());
            }
            dstart += n;
            size -= n;
        } else if let Some(off) = name.strip_prefix('/') {
            if let Ok(off) = off.parse::<usize>() {
                let rest = gnu_names.get(off..).ok_or("Invalid GNU ar name offset")?;
                let end = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
                name = String::from_utf8_lossy(&rest[..end])
                    .trim_end_matches('/')
                    .to_string();
            }
        } else if let Some(n) = name.strip_suffix('/') {
            name = n.to_string();
        }
        let name = opts.rename_files.get(&name).cloned().unwrap_or(name);
        let segs = normalize(&name);
        if segs.is_empty() {
            return Err(format!("Failed to extract {}, empty file path", name));
        }
        let out = join_rel(root, &segs);
        if let Some(p) = out.parent() {
            fs::create_dir_all(p).map_err(|e| io_err("Failed to create directory", p, e))?;
        }
        fs::write(&out, &buf[dstart..dstart + size])
            .map_err(|e| io_err("Failed to write", &out, e))?;
        #[cfg(unix)]
        fs::set_permissions(&out, fs::Permissions::from_mode((mode & 0o7777) | 0o400))
            .map_err(|e| io_err("Failed to chmod", &out, e))?;
        #[cfg(not(unix))]
        let _ = mode;
        set_mtime(&out, unix_time(mtime)?)?;
    }
    Ok(())
}

// ===========================================================================
// Public entry point
// ===========================================================================

/// Extract `archive` into `dest` following Bazel's decompressor semantics.
pub fn extract(archive: &Path, dest: &Path, opts: &ExtractOptions) -> Result<(), String> {
    let _span = zel_util::phase_timing::span("repo_extract");
    if opts.strip_prefix.as_ref().is_some_and(|p| !p.is_empty()) && opts.strip_components != 0 {
        return Err("Only one of 'strip_prefix' or 'strip_components' can be set".to_string());
    }
    let kind = match &opts.archive_type {
        Some(t) if !t.is_empty() => kind_for_type(t)?,
        _ => detect_kind(archive)?,
    };
    let add = normalize(&opts.add_prefix);
    if add.first().map(|s| s == "..").unwrap_or(false) {
        return Err(format!(
            "add_prefix '{}' escapes the destination directory",
            opts.add_prefix
        ));
    }
    let root = join_rel(dest, &add);
    let raw = fs::read(archive).map_err(|e| io_err("Error reading archive", archive, e))?;
    match kind {
        ArchiveKind::Zip => extract_zip(&raw, archive, &root, opts),
        ArchiveKind::Tar => extract_tar(&raw, archive, &root, opts),
        ArchiveKind::TarGz => {
            let tar = tar_stream_or_error(gunzip(&raw))
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            drop(raw);
            extract_tar(&tar, archive, &root, opts)
        }
        ArchiveKind::Gz => {
            let (data, fname, mtime) =
                gunzip_with_metadata(&raw).map_err(|e| format!("{}: {}", archive.display(), e))?;
            let out = extract_single_file(data, fname, ArchiveKind::Gz, archive, &root, opts)?;
            set_gzip_mtime(&out, mtime)
        }
        ArchiveKind::TarXz => {
            let tar = tar_stream_or_error(crate::codecs::xz_decompress_concatenated(&raw))
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            drop(raw);
            extract_tar(&tar, archive, &root, opts)
        }
        ArchiveKind::Xz => {
            let data = crate::codecs::xz_decompress(&raw)
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            extract_single_file(data, None, ArchiveKind::Xz, archive, &root, opts).map(|_| ())
        }
        ArchiveKind::TarZst => {
            let tar = tar_stream_or_error(crate::codecs::zstd_decompress(&raw))
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            drop(raw);
            extract_tar(&tar, archive, &root, opts)
        }
        ArchiveKind::Zst => {
            let data = crate::codecs::zstd_decompress(&raw)
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            extract_single_file(data, None, ArchiveKind::Zst, archive, &root, opts).map(|_| ())
        }
        ArchiveKind::TarBz2 => {
            let tar = tar_stream_or_error(crate::codecs::bunzip2(&raw))
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            drop(raw);
            extract_tar(&tar, archive, &root, opts)
        }
        ArchiveKind::Bz2 => {
            let data = crate::codecs::bunzip2(&raw)
                .map_err(|e| format!("{}: {}", archive.display(), e))?;
            extract_single_file(data, None, ArchiveKind::Bz2, archive, &root, opts).map(|_| ())
        }
        ArchiveKind::SevenZ => crate::codecs::extract_7z(&raw, archive, &root, opts),
        ArchiveKind::Ar => extract_ar(&raw, archive, &root, opts),
        k => Err(unsupported(k)),
    }
}

fn extract_single_file(
    data: Vec<u8>,
    header_name: Option<String>,
    kind: ArchiveKind,
    archive: &Path,
    root: &Path,
    opts: &ExtractOptions,
) -> Result<PathBuf, String> {
    let name = if let Some(n) = header_name.filter(|n| !n.trim().is_empty()) {
        n
    } else {
        let base = archive
            .file_name()
            .ok_or("Archive has no filename")?
            .to_string_lossy();
        let lower = base.to_ascii_lowercase();
        let suffixes: &[(&str, &str)] = match kind {
            ArchiveKind::Gz => &[
                (".svgz", ".svg"),
                (".cpgz", ".cpio"),
                (".tgz", ".tar"),
                (".taz", ".tar"),
                (".wmz", ".wmf"),
                (".emz", ".emf"),
                (".gz", ""),
                (".z", ""),
                ("-gz", ""),
                ("-z", ""),
                ("_z", ""),
            ],
            ArchiveKind::Bz2 => &[
                (".tar.bz2", ".tar"),
                (".tbz2", ".tar"),
                (".tbz", ".tar"),
                (".bz2", ""),
                (".bz", ""),
            ],
            ArchiveKind::Xz => &[(".txz", ".tar"), (".xz", ""), ("-xz", "")],
            ArchiveKind::Zst => &[(".zst", "")],
            _ => unreachable!("not a single-file compression format"),
        };
        if let Some((suffix, replacement)) = suffixes
            .iter()
            .filter(|(suffix, _)| base.len() > suffix.len() && lower.ends_with(suffix))
            .min_by_key(|(suffix, _)| suffix.len())
        {
            format!("{}{}", &base[..base.len() - suffix.len()], replacement)
        } else if suffixes
            .iter()
            .any(|(suffix, replacement)| lower == *suffix && replacement.is_empty())
        {
            return Err(format!("Failed to extract {base}, empty file path"));
        } else {
            base.into_owned()
        }
    };
    let name = opts.rename_files.get(&name).cloned().unwrap_or(name);
    let segs = normalize(&name);
    if segs.is_empty() {
        return Err(format!("Failed to extract {}, empty file path", name));
    }
    let out = join_rel(root, &segs);
    if let Some(p) = out.parent() {
        fs::create_dir_all(p).map_err(|e| io_err("Failed to create directory", p, e))?;
    }
    fs::write(&out, data).map_err(|e| io_err("Failed to write", &out, e))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn tmpdir(name: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("zel-archive-test-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn crc32_matches_the_bytewise_definition() {
        fn bytewise(data: &[u8]) -> u32 {
            let mut c = 0xFFFF_FFFFu32;
            for &b in data {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xEDB88320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        }
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 + i / 7) as u8).collect();
        for len in [0, 1, 7, 8, 9, 15, 16, 17, 63, 64, 65, 1000] {
            assert_eq!(crc32(&data[..len]), bytewise(&data[..len]), "{len}");
        }
    }

    #[test]
    fn gunzip_allocates_the_trailer_size_once() {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i / 7 % 251) as u8).collect();
        let gz = zel_util::deflate::gzip(&data);
        let out = gunzip(&gz).unwrap();
        assert_eq!(out, data);
        assert_eq!(out.capacity(), data.len());
        // A trailer claiming far more than deflate can produce is not trusted as a size: nothing
        // is reserved for it, and the (existing) ISIZE check is what rejects the stream.
        let mut bad = gz;
        let n = bad.len();
        bad[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(gunzip(&bad).is_err());
    }

    #[test]
    fn gunzip_size_trailer_is_only_a_hint_for_multi_member_files() {
        // The trailer describes the last member only, so the hint is far too small here: the
        // buffer has to grow past it and the output must still be complete.
        let first: Vec<u8> = (0..2_000_000u32).map(|i| (i % 253) as u8).collect();
        let second = b"tail".to_vec();
        let mut gz = zel_util::deflate::gzip(&first);
        gz.extend(zel_util::deflate::gzip(&second));
        let mut want = first;
        want.extend(second);
        assert_eq!(gunzip(&gz).unwrap(), want);
    }

    fn have(cmd: &str) -> bool {
        Command::new(cmd).arg("--help").output().is_ok()
    }

    // --- tiny builders for tar ---
    fn tar_header(name: &str, typeflag: u8, size: usize, mode: u32, link: &str) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..name.len().min(100)].copy_from_slice(&name.as_bytes()[..name.len().min(100)]);
        h[100..108].copy_from_slice(format!("{:07o}\0", mode).as_bytes());
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", size).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = typeflag;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{:06o}\0 ", sum).as_bytes());
        h
    }
    fn tar_add(t: &mut Vec<u8>, name: &str, typeflag: u8, data: &[u8], mode: u32, link: &str) {
        t.extend(tar_header(name, typeflag, data.len(), mode, link));
        t.extend_from_slice(data);
        t.extend(vec![0u8; (512 - data.len() % 512) % 512]);
    }
    fn tar_end(t: &mut Vec<u8>) {
        t.extend(vec![0u8; 1024]);
    }

    // --- stored-block gzip/zip builders ---
    fn deflate_stored(data: &[u8]) -> Vec<u8> {
        let mut o = Vec::new();
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&[][..]]
        } else {
            data.chunks(65535).collect()
        };
        for (i, c) in chunks.iter().enumerate() {
            o.push(if i + 1 == chunks.len() { 1 } else { 0 });
            o.extend_from_slice(&(c.len() as u16).to_le_bytes());
            o.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
            o.extend_from_slice(c);
        }
        o
    }
    fn gzip_stored(data: &[u8]) -> Vec<u8> {
        let mut o = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
        o.extend(deflate_stored(data));
        o.extend_from_slice(&crc32(data).to_le_bytes());
        o.extend_from_slice(&(data.len() as u32).to_le_bytes());
        o
    }
    struct ZE<'a> {
        name: &'a str,
        data: &'a [u8],
        attr: u32,
        deflate: bool,
    }
    fn build_zip(entries: &[ZE]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for e in entries {
            let off = out.len() as u32;
            let (method, body) = if e.deflate {
                (8u16, deflate_stored(e.data))
            } else {
                (0u16, e.data.to_vec())
            };
            let crc = crc32(e.data);
            out.extend_from_slice(&[0x50, 0x4b, 3, 4, 20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(e.name.as_bytes());
            out.extend_from_slice(&body);
            cd.extend_from_slice(&[0x50, 0x4b, 1, 2, 20, 3, 20, 0, 0, 0]);
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&[0, 0, 0, 0]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(body.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            cd.extend_from_slice(&e.attr.to_le_bytes());
            cd.extend_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(e.name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&[0x50, 0x4b, 5, 6, 0, 0, 0, 0]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn empty_archives_only_require_a_present_prefix() {
        let d = tmpdir("empty-prefix");
        let mut tar = Vec::new();
        tar_end(&mut tar);
        fs::write(d.join("empty.tar"), tar).unwrap();
        fs::write(d.join("empty.zip"), build_zip(&[])).unwrap();
        for archive in ["empty.tar", "empty.zip"] {
            extract(&d.join(archive), &d.join("out"), &ExtractOptions::default()).unwrap();
            let opts = ExtractOptions {
                strip_prefix: Some("missing".into()),
                ..ExtractOptions::default()
            };
            assert!(extract(&d.join(archive), &d.join("out"), &opts)
                .unwrap_err()
                .contains("Prefix"));
            let opts = ExtractOptions {
                strip_prefix: Some(String::new()),
                ..ExtractOptions::default()
            };
            assert!(extract(&d.join(archive), &d.join("out"), &opts)
                .unwrap_err()
                .contains("Prefix"));
        }
    }

    #[test]
    fn many_files_are_written_in_parallel_with_the_same_result() {
        let d = tmpdir("parallel-write");
        let mut tar = Vec::new();
        tar_add(&mut tar, "pkg/", b'5', b"", 0o755, "");
        for i in 0..600 {
            let name = format!("pkg/d{}/f{i}.txt", i % 7);
            let mode = if i % 5 == 0 { 0o755 } else { 0o644 };
            tar_add(
                &mut tar,
                &name,
                b'0',
                format!("content {i}").as_bytes(),
                mode,
                "",
            );
        }
        tar_add(&mut tar, "pkg/link", b'2', b"", 0o777, "d0/f0.txt");
        tar_end(&mut tar);
        fs::write(d.join("a.tar"), &tar).unwrap();
        let opts = ExtractOptions {
            strip_prefix: Some("pkg".into()),
            ..ExtractOptions::default()
        };
        extract(&d.join("a.tar"), &d.join("out"), &opts).unwrap();
        for i in 0..600 {
            let p = d.join(format!("out/d{}/f{i}.txt", i % 7));
            assert_eq!(fs::read_to_string(&p).unwrap(), format!("content {i}"));
            #[cfg(unix)]
            {
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, if i % 5 == 0 { 0o755 } else { 0o644 }, "{i}");
            }
        }
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(d.join("out/link")).unwrap(),
            PathBuf::from("d0/f0.txt")
        );
    }

    #[test]
    fn duplicate_paths_keep_the_last_entry_even_with_many_files() {
        let d = tmpdir("parallel-dup");
        let mut tar = Vec::new();
        for i in 0..400 {
            tar_add(&mut tar, &format!("f{i}"), b'0', b"first", 0o644, "");
        }
        tar_add(&mut tar, "f7", b'0', b"second", 0o644, "");
        tar_end(&mut tar);
        fs::write(d.join("a.tar"), &tar).unwrap();
        extract(&d.join("a.tar"), &d.join("out"), &ExtractOptions::default()).unwrap();
        assert_eq!(fs::read_to_string(d.join("out/f7")).unwrap(), "second");
        assert_eq!(fs::read_to_string(d.join("out/f8")).unwrap(), "first");
    }

    #[test]
    fn a_file_that_meets_a_directory_fails_with_many_files() {
        let d = tmpdir("parallel-dir-clash");
        let mut tar = Vec::new();
        for i in 0..400 {
            tar_add(&mut tar, &format!("f{i}"), b'0', b"x", 0o644, "");
        }
        tar_add(&mut tar, "clash/", b'5', b"", 0o755, "");
        tar_add(&mut tar, "clash", b'0', b"x", 0o644, "");
        tar_end(&mut tar);
        fs::write(d.join("a.tar"), &tar).unwrap();
        let err =
            extract(&d.join("a.tar"), &d.join("out"), &ExtractOptions::default()).unwrap_err();
        assert!(err.contains("clash"), "{err}");
    }

    fn entries_for(names: &[&str]) -> Vec<Entry> {
        names
            .iter()
            .map(|n| Entry {
                name: (*n).to_string(),
                kind: Kind::File,
                mode: 0o644,
                mtime: None,
                data: Data::None,
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn parallel_writes_are_refused_into_a_destination_with_aliases() {
        let d = tmpdir("parallel-plain-dest");
        let root = d.join("out");
        fs::create_dir_all(root.join("sub")).unwrap();
        assert!(destination_is_plain(&root));
        fs::write(root.join("sub/file"), "x").unwrap();
        assert!(destination_is_plain(&root));
        fs::hard_link(root.join("sub/file"), root.join("linked")).unwrap();
        assert!(!destination_is_plain(&root));
        fs::remove_file(root.join("linked")).unwrap();
        fs::remove_file(root.join("sub/file")).unwrap();
        assert!(destination_is_plain(&root));
        std::os::unix::fs::symlink("sub", root.join("alias")).unwrap();
        assert!(!destination_is_plain(&root));
    }

    #[cfg(unix)]
    #[test]
    fn many_files_into_a_destination_with_a_symlink_keep_archive_order() {
        // `a` is a symlink to `b`; ordered extraction writes `a` (through the link) and then
        // `b`, so `b` ends with the later entry's content. It must not depend on thread timing.
        let d = tmpdir("parallel-alias-dest");
        let root = d.join("out");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("b"), "old").unwrap();
        std::os::unix::fs::symlink("b", root.join("a")).unwrap();
        let mut tar = Vec::new();
        for i in 0..400 {
            tar_add(&mut tar, &format!("f{i}"), b'0', b"x", 0o644, "");
        }
        tar_add(&mut tar, "a", b'0', b"first", 0o644, "");
        tar_add(&mut tar, "b", b'0', b"second", 0o644, "");
        tar_end(&mut tar);
        fs::write(d.join("a.tar"), &tar).unwrap();
        for _ in 0..20 {
            extract(&d.join("a.tar"), &root, &ExtractOptions::default()).unwrap();
            assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "second");
        }
    }

    #[test]
    fn parallel_writes_are_refused_when_paths_could_alias_or_nest() {
        let opts = ExtractOptions::default();
        let many = |extra: &[&str]| {
            let mut v: Vec<String> = (0..300).map(|i| format!("f{i}")).collect();
            v.extend(extra.iter().map(|s| (*s).to_string()));
            let refs: Vec<&str> = v.iter().map(String::as_str).collect();
            files_can_be_written_in_parallel(&entries_for(&refs), &[], &opts)
        };
        assert!(many(&["d/a", "d/b"]));
        // Same path modulo case, a file that is another entry's parent, non-ASCII names.
        assert!(!many(&["F1"]));
        assert!(!many(&["a", "a/b"]));
        assert!(!many(&["d/\u{e9}"]));
        assert!(!many(&["trailing."]));
    }

    #[test]
    fn tar_preserves_file_mtime_and_special_mode_bits() {
        let d = tmpdir("tar-metadata");
        let mut tar = Vec::new();
        let mut header = tar_header("file", b'0', 4, 0o6751, "");
        header[136..148].copy_from_slice(b"00000000173\0");
        tar.extend(header);
        tar.extend(b"data");
        tar.extend(vec![0; 508]);
        tar_end(&mut tar);
        fs::write(d.join("x.tar"), tar).unwrap();
        extract(&d.join("x.tar"), &d.join("out"), &ExtractOptions::default()).unwrap();
        let metadata = fs::metadata(d.join("out/file")).unwrap();
        #[cfg(unix)]
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o6751);
        assert_eq!(
            metadata.modified().unwrap(),
            UNIX_EPOCH + Duration::from_secs(123)
        );
    }

    #[test]
    fn archive_metadata_is_preserved_for_gzip_ar_pax_and_sevenz() {
        let d = tmpdir("format-metadata");
        let opts = ExtractOptions::default();
        let mut gzip = gzip_stored(b"payload");
        gzip[4..8].copy_from_slice(&123u32.to_le_bytes());
        fs::write(d.join("file.GZ"), gzip).unwrap();
        extract(
            &d.join("file.GZ"),
            &d.join("gzip"),
            &ExtractOptions {
                archive_type: Some("gz".into()),
                ..opts.clone()
            },
        )
        .unwrap();

        let mut ar = b"!<arch>\n".to_vec();
        ar.extend(
            format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                "file/", 123, 0, 0, "107751", 4
            )
            .as_bytes(),
        );
        ar.extend(b"data");
        fs::write(d.join("file.ar"), ar).unwrap();
        extract(&d.join("file.ar"), &d.join("ar"), &opts).unwrap();

        for (name, value, expected) in [
            (
                "positive",
                "123.456789",
                UNIX_EPOCH + Duration::from_millis(123456),
            ),
            (
                "negative",
                "-123.456789",
                UNIX_EPOCH - Duration::from_millis(123456),
            ),
        ] {
            let mut tar = Vec::new();
            tar_add(
                &mut tar,
                "PaxHeader",
                b'x',
                &pax_record("mtime", value),
                0o644,
                "",
            );
            tar_add(&mut tar, "file", b'0', b"data", 0o644, "");
            tar_end(&mut tar);
            let archive = d.join(format!("{name}.tar"));
            fs::write(&archive, tar).unwrap();
            let result = extract(&archive, &d.join(name), &opts);
            #[cfg(unix)]
            if name == "negative" {
                assert!(result
                    .unwrap_err()
                    .contains("Failed to set modification time"));
                assert_eq!(fs::read(d.join(name).join("file")).unwrap(), b"data");
                continue;
            }
            result.unwrap();
            assert_eq!(
                fs::metadata(d.join(name).join("file"))
                    .unwrap()
                    .modified()
                    .unwrap(),
                expected
            );
        }
        let mut tar = Vec::new();
        let mut header = tar_header("file", b'0', 0, 0o644, "");
        header[136..148].fill(0xff);
        header[140..148].copy_from_slice(&(-123i64).to_be_bytes());
        tar.extend(header);
        tar_end(&mut tar);
        fs::write(d.join("gnu-negative.tar"), tar).unwrap();
        extract(&d.join("gnu-negative.tar"), &d.join("gnu-negative"), &opts).unwrap();
        assert_eq!(
            fs::metadata(d.join("gnu-negative/file"))
                .unwrap()
                .modified()
                .unwrap(),
            UNIX_EPOCH - Duration::from_secs(123)
        );

        // Unencoded 7z header containing one empty regular file with an NTFS mtime.
        let mut header = vec![1, 5, 1, 14, 1, 0x80, 15, 1, 0x80, 17, 11, 0];
        for ch in "file\0".encode_utf16() {
            header.extend(ch.to_le_bytes());
        }
        header.extend([20, 10, 1, 0]);
        let ticks = (11_644_473_600_000u64 + 123456) * 10_000 + 7890;
        header.extend(ticks.to_le_bytes());
        header.extend([0, 0]);
        let mut sevenz = vec![0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0, 4, 0, 0, 0, 0];
        sevenz.extend(0u64.to_le_bytes());
        sevenz.extend((header.len() as u64).to_le_bytes());
        sevenz.extend(crc32(&header).to_le_bytes());
        let start_crc = crc32(&sevenz[12..32]);
        sevenz[8..12].copy_from_slice(&start_crc.to_le_bytes());
        sevenz.extend(header);
        fs::write(d.join("file.7z"), sevenz).unwrap();
        extract(&d.join("file.7z"), &d.join("sevenz"), &opts).unwrap();
        for (format, millis) in [("gzip", 123000000), ("ar", 123000), ("sevenz", 123456)] {
            assert_eq!(
                fs::metadata(d.join(format).join("file"))
                    .unwrap()
                    .modified()
                    .unwrap(),
                UNIX_EPOCH + Duration::from_millis(millis),
                "{format}"
            );
        }
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(d.join("ar/file"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o7751
        );
    }

    #[test]
    fn pax_sparse_formats_expand_and_reject_invalid_maps() {
        let d = tmpdir("pax-sparse");
        let record = pax_record;
        for version in ["0.0", "0.1", "1.0", "bad"] {
            let mut pax = Vec::new();
            if version == "1.0" {
                pax.extend(record("GNU.sparse.major", "1"));
                pax.extend(record("GNU.sparse.minor", "0"));
                pax.extend(record("GNU.sparse.realsize", "12"));
            } else {
                pax.extend(record("GNU.sparse.size", "12"));
            }
            pax.extend(record("GNU.sparse.name", "file"));
            if version == "0.0" {
                for (key, value) in [
                    ("GNU.sparse.offset", "2"),
                    ("GNU.sparse.numbytes", "3"),
                    ("GNU.sparse.offset", "9"),
                    ("GNU.sparse.numbytes", "2"),
                ] {
                    pax.extend(record(key, value));
                }
            } else if version != "1.0" {
                pax.extend(record(
                    "GNU.sparse.map",
                    if version == "bad" {
                        "9,3,2,2"
                    } else {
                        "2,3,9,2"
                    },
                ));
            }
            let mut payload = Vec::new();
            if version == "1.0" {
                payload.extend(b"2\n2\n3\n9\n2\n");
                payload.resize(512, 0);
            }
            payload.extend(b"abcXY");
            let mut tar = Vec::new();
            tar_add(&mut tar, "PaxHeader", b'x', &pax, 0o644, "");
            tar_add(&mut tar, "placeholder", b'0', &payload, 0o644, "");
            tar_end(&mut tar);
            let archive = d.join(format!("{version}.tar"));
            let out = d.join(version);
            fs::write(&archive, tar).unwrap();
            let result = extract(&archive, &out, &ExtractOptions::default());
            if version == "bad" {
                assert!(result.unwrap_err().contains("Corrupted GNU sparse"));
            } else {
                result.unwrap();
                assert_eq!(fs::read(out.join("file")).unwrap(), b"\0\0abc\0\0\0\0XY\0");
            }
        }
    }

    fn pax_record(key: &str, value: &str) -> Vec<u8> {
        let body = format!(" {key}={value}\n");
        let mut len = body.len() + 1;
        while len != body.len() + len.to_string().len() {
            len = body.len() + len.to_string().len();
        }
        format!("{len}{body}").into_bytes()
    }

    #[test]
    fn sparse_maps_validate_bounds_before_allocating() {
        for (size, chunks, packed) in [
            (12, vec![(10, 3)], b"abc".as_slice()),
            (12, vec![(2, 3), (4, 2)], b"abcXY"),
            (12, vec![(2, 3)], b"ab"),
            (12, vec![(2, 2)], b"abc"),
            (12, vec![(13, 0)], b""),
            (usize::MAX, vec![(usize::MAX, 1)], b"a"),
            (usize::MAX, vec![(0, usize::MAX)], b"a"),
        ] {
            let data = Data::Sparse {
                data_start: 0,
                stored_size: packed.len(),
                realsize: size,
                chunks,
            };
            assert!(entry_data(packed, &data, Path::new("bad.tar"), "file")
                .unwrap_err()
                .contains("Corrupted GNU sparse"));
        }
        let data = Data::Sparse {
            data_start: 0,
            stored_size: 0,
            realsize: 12,
            chunks: vec![(12, 0)],
        };
        assert_eq!(
            entry_data(b"", &data, Path::new("hole.tar"), "file").unwrap(),
            vec![0; 12]
        );
        for map in ["1", "1,2,3", "-1,2", "18446744073709551616,2"] {
            assert!(pax_sparse_map(map).is_err(), "{map}");
        }
        for map in [
            b"1\n2\n".as_slice(),
            b"18446744073709551615\n",
            b"1\n2\n3\n",
            b"1\n-1\n2\n",
        ] {
            assert!(pax_sparse_data_map(map).is_err());
        }
        assert!(parse_pax(b"18446744073709551615 GNU.sparse.size=1\n").is_err());
    }

    #[test]
    fn pax_sparse_rejects_incomplete_or_unknown_metadata() {
        for records in [
            vec![("GNU.sparse.map", "2,3")],
            vec![("GNU.sparse.size", "12"), ("GNU.sparse.offset", "2")],
            vec![
                ("GNU.sparse.size", "12"),
                ("GNU.sparse.offset", "2"),
                ("GNU.sparse.offset", "4"),
            ],
            vec![("GNU.sparse.size", "12"), ("GNU.sparse.numbytes", "2")],
            vec![
                ("GNU.sparse.size", "12"),
                ("GNU.sparse.map", "2,3"),
                ("GNU.sparse.numblocks", "2"),
            ],
            vec![
                ("GNU.sparse.realsize", "12"),
                ("GNU.sparse.major", "2"),
                ("GNU.sparse.minor", "0"),
            ],
        ] {
            let pax: Vec<u8> = records.iter().flat_map(|(k, v)| pax_record(k, v)).collect();
            let mut tar = Vec::new();
            tar_add(&mut tar, "PaxHeader", b'x', &pax, 0o644, "");
            tar_add(&mut tar, "file", b'0', b"abc", 0o644, "");
            tar_end(&mut tar);
            assert!(parse_tar(&tar).is_err(), "{records:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn gnu_tar_pax_sparse_roundtrip() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;
        let Some(tar) = ["gtar", "tar"].into_iter().find(|bin| {
            Command::new(bin).arg("--version").output().is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).contains("GNU tar")
            })
        }) else {
            eprintln!("SKIP gnu_tar_pax_sparse_roundtrip: GNU tar unavailable");
            return;
        };
        let d = tmpdir("gnu-pax-sparse");
        let payload = d.join("payload");
        let mut file = fs::File::create(&payload).unwrap();
        file.seek(SeekFrom::Start(8192)).unwrap();
        file.write_all(b"payload").unwrap();
        file.seek(SeekFrom::Start(8388607)).unwrap();
        file.write_all(&[0]).unwrap();
        // Flush before sampling `st_blocks`: with delayed allocation (APFS) the
        // block count seen here can differ from what GNU tar stats later.
        file.sync_all().unwrap();
        drop(file);
        let metadata = fs::metadata(&payload).unwrap();
        let allocated = metadata.blocks() * 512;
        if allocated >= metadata.len() {
            eprintln!(
                "SKIP gnu_tar_pax_sparse_roundtrip: filesystem reports no sparse holes \
                 ({} allocated bytes for {} bytes); GNU tar requires a sparse stat result",
                allocated,
                metadata.len()
            );
            return;
        }
        for version in ["0.0", "0.1", "1.0"] {
            let archive = d.join(format!("{version}.tar"));
            let status = Command::new(tar)
                .current_dir(&d)
                .args(["--format=pax", "--sparse", "--hole-detection=raw"])
                .arg(format!("--sparse-version={version}"))
                .arg("-cf")
                .arg(&archive)
                .arg("payload")
                .status()
                .unwrap();
            assert!(status.success());
            let archive_data = fs::read(&archive).unwrap();
            let has_sparse = parse_tar(&archive_data)
                .unwrap()
                .iter()
                .any(|entry| matches!(&entry.data, Data::Sparse { .. }));
            if !has_sparse {
                // GNU tar only emits sparse members when its own stat reports
                // holes. Some filesystems (APFS on macOS runners) can allocate
                // the holes between our check and tar's, which makes tar store
                // a plain member. That is an environment change, not a parser
                // bug, so skip instead of failing.
                let now = fs::metadata(&payload).unwrap();
                let now_allocated = now.blocks() * 512;
                if now_allocated >= now.len() {
                    eprintln!(
                        "SKIP gnu_tar_pax_sparse_roundtrip: payload lost its sparse holes \
                         ({allocated} -> {now_allocated} allocated bytes for {} bytes)",
                        now.len()
                    );
                    return;
                }
            }
            assert!(
                has_sparse,
                "{tar} sparse {version}: {allocated} allocated bytes for {} bytes",
                metadata.len()
            );
            let out = d.join(format!("out-{version}"));
            extract(&archive, &out, &ExtractOptions::default()).unwrap();
            assert_eq!(
                fs::read(out.join("payload")).unwrap(),
                fs::read(d.join("payload")).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn zip_duplicate_entries_and_empty_symlink() {
        let d = tmpdir("zip-duplicates");
        let z = build_zip(&[
            ZE {
                name: "same",
                data: b"old",
                attr: 0o100644 << 16,
                deflate: false,
            },
            ZE {
                name: "same",
                data: b"new",
                attr: 0o100644 << 16,
                deflate: false,
            },
            ZE {
                name: "link",
                data: b"",
                attr: 0o120777 << 16,
                deflate: false,
            },
        ]);
        fs::write(d.join("x.zip"), z).unwrap();
        extract(&d.join("x.zip"), &d.join("out"), &ExtractOptions::default()).unwrap();
        assert_eq!(fs::read(d.join("out/same")).unwrap(), b"new");
        assert_eq!(fs::read_link(d.join("out/link")).unwrap(), Path::new("."));
    }

    #[test]
    fn zip_duplicates_keep_first_position_with_last_entry_data() {
        let d = tmpdir("zip-duplicate-order");
        let z = build_zip(&[
            ZE {
                name: "same",
                data: b"/invalid",
                attr: 0o120777 << 16,
                deflate: false,
            },
            ZE {
                name: "other",
                data: b"other",
                attr: 0o100644 << 16,
                deflate: false,
            },
            ZE {
                name: "same",
                data: b"new",
                attr: 0o107751 << 16,
                deflate: false,
            },
        ]);
        fs::write(d.join("x.zip"), &z).unwrap();
        extract(&d.join("x.zip"), &d.join("out"), &ExtractOptions::default()).unwrap();
        assert_eq!(fs::read(d.join("out/same")).unwrap(), b"new");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(d.join("out/same"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o7751
        );
        let opts = ExtractOptions {
            rename_files: BTreeMap::from([("other".into(), "same".into())]),
            ..ExtractOptions::default()
        };
        extract(&d.join("x.zip"), &d.join("renamed"), &opts).unwrap();
        assert_eq!(fs::read(d.join("renamed/same")).unwrap(), b"other");
    }

    #[test]
    fn zip_mtime_uses_local_timezone() {
        if let Ok(case) = std::env::var("ZEL_ZIP_TIME_CASE") {
            let d = tmpdir(&format!("zip-time-{case}"));
            let mut z = build_zip(&[ZE {
                name: "file",
                data: b"content",
                attr: 0o100644 << 16,
                deflate: false,
            }]);
            let cd = z.windows(4).position(|s| s == [0x50, 0x4b, 1, 2]).unwrap();
            let date: u16 = ((2023 - 1980) << 9) | (8 << 5) | 15;
            let time: u16 = (12 << 11) | (34 << 5) | 28;
            z[cd + 12..cd + 14].copy_from_slice(&time.to_le_bytes());
            z[cd + 14..cd + 16].copy_from_slice(&date.to_le_bytes());
            fs::write(d.join("x.zip"), &z).unwrap();
            extract(&d.join("x.zip"), &d.join("out"), &ExtractOptions::default()).unwrap();
            let expected = 1_692_102_896 + if case == "pacific" { 7 * 3600 } else { 0 };
            assert_eq!(
                fs::metadata(d.join("out/file"))
                    .unwrap()
                    .modified()
                    .unwrap(),
                UNIX_EPOCH + Duration::from_secs(expected)
            );
            for (date, time) in [(0u16, 0u16), (u16::MAX, u16::MAX)] {
                z[cd + 12..cd + 14].copy_from_slice(&time.to_le_bytes());
                z[cd + 14..cd + 16].copy_from_slice(&date.to_le_bytes());
                fs::write(d.join("invalid.zip"), &z).unwrap();
                extract(
                    &d.join("invalid.zip"),
                    &d.join("invalid"),
                    &ExtractOptions::default(),
                )
                .unwrap();
                let expected = 315_532_800 + if case == "pacific" { 8 * 3600 } else { 0 };
                assert_eq!(
                    fs::metadata(d.join("invalid/file"))
                        .unwrap()
                        .modified()
                        .unwrap(),
                    UNIX_EPOCH + Duration::from_secs(expected)
                );
            }
        } else {
            for (case, zone) in [("utc", "UTC0"), ("pacific", "PST8PDT")] {
                let status = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "archive::tests::zip_mtime_uses_local_timezone"])
                    .env("ZEL_ZIP_TIME_CASE", case)
                    .env("TZ", zone)
                    .status()
                    .unwrap();
                assert!(status.success(), "timezone case {case} failed");
            }
        }
    }

    #[test]
    fn single_file_names_follow_compressor_suffixes() {
        let d = tmpdir("single-suffixes");
        let opts = ExtractOptions::default();
        for (archive, kind, expected) in [
            ("test.GZ", ArchiveKind::Gz, "test"),
            ("test.BZ2", ArchiveKind::Bz2, "test"),
            ("test.TAR.BZ2", ArchiveKind::Bz2, "test.TAR"),
            (".tar.bz2", ArchiveKind::Bz2, ".tar"),
            (".TGZ", ArchiveKind::Gz, ".TGZ"),
            ("test.XZ", ArchiveKind::Xz, "test"),
            ("test.SVGZ", ArchiveKind::Gz, "test.svg"),
            ("test.CPGZ", ArchiveKind::Gz, "test.cpio"),
            ("test.TGZ", ArchiveKind::Gz, "test.tar"),
            ("test.TBZ2", ArchiveKind::Bz2, "test.tar"),
            ("test.TXZ", ArchiveKind::Xz, "test.tar"),
            ("test.ZST", ArchiveKind::Zst, "test"),
        ] {
            let root = d.join(archive);
            extract_single_file(
                b"data".to_vec(),
                None,
                kind,
                Path::new(archive),
                &root,
                &opts,
            )
            .unwrap();
            assert_eq!(fs::read(root.join(expected)).unwrap(), b"data");
        }
        assert!(
            extract_single_file(vec![], None, ArchiveKind::Gz, Path::new(".gz"), &d, &opts,)
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn single_file_and_sevenz_extraction_respect_umask() {
        if std::env::var_os("ZEL_ARCHIVE_UMASK_CASE").is_some() {
            unsafe {
                libc::umask(0o027);
            }
            let d = tmpdir("umask");
            extract_single_file(
                b"data".to_vec(),
                None,
                ArchiveKind::Gz,
                Path::new("file.GZ"),
                &d.join("gzip"),
                &ExtractOptions::default(),
            )
            .unwrap();
            extract_entries_7z(
                b"data",
                vec![SevenZEntry {
                    name: "file".into(),
                    is_dir: false,
                    mode: Some(0o7777),
                    mtime: None,
                    start: 0,
                    len: 4,
                }],
                Path::new("file.7z"),
                &d.join("sevenz"),
                &ExtractOptions::default(),
            )
            .unwrap();
            for format in ["gzip", "sevenz"] {
                assert_eq!(
                    fs::metadata(d.join(format).join("file"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o7777,
                    0o640,
                );
            }
        } else {
            assert!(Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "archive::tests::single_file_and_sevenz_extraction_respect_umask"
                ])
                .env("ZEL_ARCHIVE_UMASK_CASE", "1")
                .status()
                .unwrap()
                .success());
        }
    }

    // --- known vectors (generated with gzip(1) / zlib) ---
    // gzip -9 of b"hello hello hello hello\n" (fixed Huffman with back-reference)
    fn hello_gz() -> Vec<u8> {
        let out = Command::new("sh")
            .arg("-c")
            .arg("printf 'hello hello hello hello\\n' | gzip -9n")
            .output();
        match out {
            Ok(o) if o.status.success() => o.stdout,
            _ => Vec::new(),
        }
    }

    #[test]
    fn crc32_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn inflate_stored_and_errors() {
        let (o, used) = inflate(&deflate_stored(b"abc")).unwrap();
        assert_eq!(o, b"abc");
        assert_eq!(used, 8);
        assert!(inflate(&[]).is_err());
        assert!(inflate(&[0x07]).is_err()); // bad block type 3
        assert!(inflate(&[0x01, 0x03, 0x00, 0x00, 0x00]).is_err()); // nlen mismatch
        assert!(inflate(&[0x01, 0x03, 0x00, 0xfc, 0xff, b'a']).is_err()); // truncated
    }

    #[test]
    fn inflate_fixed_huffman() {
        // zlib raw deflate of "a" * 10, fixed huffman: 4b 4c 84 01 00
        let (o, _) = inflate(&[0x4b, 0x4c, 0x84, 0x01, 0x00]).unwrap();
        assert_eq!(o, b"aaaaaaaaaa");
        // inflate_limit
        assert!(inflate_limit(&[0x4b, 0x4c, 0x84, 0x01, 0x00], 5).is_err());
    }

    #[test]
    fn inflate_garbage_does_not_panic() {
        let mut seed = 12345u32;
        for len in 0..200 {
            let mut v = Vec::new();
            for _ in 0..len {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                v.push((seed >> 24) as u8);
            }
            let _ = inflate(&v);
            let _ = gunzip(&v);
            let _ = parse_tar(&v);
            let _ = parse_zip(&v, Path::new("fuzz.zip"));
        }
    }

    #[test]
    fn gzip_roundtrip_system() {
        let gz = hello_gz();
        if gz.is_empty() {
            return;
        }
        assert_eq!(gunzip(&gz).unwrap(), b"hello hello hello hello\n");
        let mut bad = gz;
        let n = bad.len();
        bad[n - 8] ^= 0xff;
        assert!(gunzip(&bad).unwrap_err().contains("CRC"));
    }

    #[test]
    fn gzip_header_flags_and_multimember() {
        // FNAME + FCOMMENT + FEXTRA + FHCRC
        let mut g = vec![0x1f, 0x8b, 8, 2 | 4 | 8 | 16, 0, 0, 0, 0, 0, 3];
        g.extend_from_slice(&[2, 0, 0xAA, 0xBB]); // extra
        g.extend_from_slice(b"name\0");
        g.extend_from_slice(b"comment\0");
        g.extend_from_slice(&[0, 0]); // hcrc
        g.extend(deflate_stored(b"xyz"));
        g.extend_from_slice(&crc32(b"xyz").to_le_bytes());
        g.extend_from_slice(&3u32.to_le_bytes());
        g.extend(gzip_stored(b"123"));
        assert_eq!(gunzip(&g).unwrap(), b"xyz123");
        assert!(gunzip(b"not gzip at all, really not").is_err());
        assert!(gunzip(&g[..12]).is_err());
    }

    #[test]
    fn gzip_uses_first_member_filename_and_last_timestamp() {
        let d = tmpdir("gzip-last-metadata");
        let member = |name: Option<&str>, mtime: u32, data: &[u8]| {
            let mut gzip = gzip_stored(data);
            gzip[4..8].copy_from_slice(&mtime.to_le_bytes());
            if let Some(name) = name {
                gzip[3] |= 8;
                gzip.splice(10..10, name.bytes().chain([0]));
            }
            gzip
        };
        for (case, first_name, last_name, expected_name) in [
            ("named", Some("first.txt"), Some("last.txt"), "first.txt"),
            ("unnamed", Some("first.txt"), None, "first.txt"),
            ("initially-unnamed", None, Some("last.txt"), "file"),
        ] {
            let mut gzip = member(first_name, 123, b"first");
            gzip.extend(member(last_name, 456, b"last"));
            let archive = d.join(format!("{case}.gz"));
            fs::write(&archive, gzip).unwrap();
            let opts = ExtractOptions {
                rename_files: BTreeMap::from([(case.into(), "file".into())]),
                ..ExtractOptions::default()
            };
            extract(&archive, &d.join(case), &opts).unwrap();
            let file = d.join(case).join(expected_name);
            assert_eq!(fs::read(&file).unwrap(), b"firstlast");
            assert_eq!(
                fs::metadata(file).unwrap().modified().unwrap(),
                UNIX_EPOCH + Duration::from_secs(456000)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn gzip_windows_timestamps_match_java_filesystem() {
        use std::os::windows::fs::MetadataExt;

        match Command::new("java").arg("--version").output() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("SKIP gzip_windows_timestamps_match_java_filesystem: Java unavailable");
                return;
            }
            result => assert!(result.unwrap().status.success()),
        }
        let d = tmpdir("gzip-windows-time");
        let source = d.join("TimestampOracle.java");
        fs::write(
            &source,
            r#"import java.io.File;
class TimestampOracle {
  public static void main(String[] args) {
    System.exit(new File(args[0]).setLastModified(Long.parseLong(args[1])) ? 0 : 2);
  }
}
"#,
        )
        .unwrap();
        for mtime in [123u32, 900_000_000, 1_692_102_896, u32::MAX] {
            let reference = d.join(format!("reference-{mtime}"));
            fs::write(&reference, b"data").unwrap();
            let oracle = Command::new("java")
                .arg(&source)
                .arg(&reference)
                .arg((u64::from(mtime) * 1_000_000).to_string())
                .output()
                .unwrap();
            let mut gzip = gzip_stored(b"data");
            gzip[4..8].copy_from_slice(&mtime.to_le_bytes());
            let archive = d.join(format!("file-{mtime}.gz"));
            fs::write(&archive, gzip).unwrap();
            let out = d.join(format!("out-{mtime}"));
            let result = extract(&archive, &out, &ExtractOptions::default());
            if oracle.status.success() {
                result.unwrap();
                assert_eq!(
                    fs::metadata(out.join(format!("file-{mtime}")))
                        .unwrap()
                        .last_write_time(),
                    fs::metadata(&reference).unwrap().last_write_time(),
                    "gzip timestamp {mtime}"
                );
            } else {
                assert_eq!(
                    oracle.status.code(),
                    Some(2),
                    "Java oracle failed: {}",
                    String::from_utf8_lossy(&oracle.stderr)
                );
                assert!(
                    result
                        .unwrap_err()
                        .contains("Failed to set modification time"),
                    "gzip timestamp {mtime}"
                );
            }
            assert_eq!(
                fs::read(out.join(format!("file-{mtime}"))).unwrap(),
                b"data"
            );
        }
    }

    #[test]
    fn tar_extract_basic() {
        let d = tmpdir("tar-basic");
        let mut t = Vec::new();
        tar_add(&mut t, "pkg/", b'5', b"", 0o755, "");
        tar_add(&mut t, "pkg/a.txt", b'0', b"hello", 0o644, "");
        tar_add(&mut t, "pkg/bin/run.sh", b'0', b"#!/bin/sh\n", 0o755, "");
        tar_add(&mut t, "pkg/link", b'2', b"", 0o777, "a.txt");
        tar_add(&mut t, "pkg/hard", b'1', b"", 0o644, "pkg/a.txt");
        tar_end(&mut t);
        fs::write(d.join("x.tar"), &t).unwrap();
        extract(&d.join("x.tar"), &d.join("out"), &ExtractOptions::default()).unwrap();
        assert_eq!(fs::read(d.join("out/pkg/a.txt")).unwrap(), b"hello");
        #[cfg(unix)]
        {
            let m = fs::metadata(d.join("out/pkg/bin/run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o111, 0o111);
            assert_eq!(
                fs::read_link(d.join("out/pkg/link")).unwrap(),
                PathBuf::from("a.txt")
            );
            assert_eq!(fs::read(d.join("out/pkg/link")).unwrap(), b"hello");
        }
        assert_eq!(fs::read(d.join("out/pkg/hard")).unwrap(), b"hello");
    }

    #[test]
    fn tar_gz_strip_prefix_add_prefix_rename() {
        let d = tmpdir("tar-gz-strip");
        let mut t = Vec::new();
        tar_add(&mut t, "top-1.0/", b'5', b"", 0o755, "");
        tar_add(&mut t, "top-1.0/src/x.c", b'0', b"int x;", 0o644, "");
        tar_add(&mut t, "other/y", b'0', b"y", 0o644, "");
        tar_add(&mut t, "top-1.0/lnk", b'2', b"", 0o777, "/top-1.0/src/x.c");
        tar_end(&mut t);
        fs::write(d.join("x.tar.gz"), gzip_stored(&t)).unwrap();
        let o = ExtractOptions {
            strip_prefix: Some("top-1.0".into()),
            add_prefix: "sub".into(),
            ..Default::default()
        };
        extract(&d.join("x.tar.gz"), &d.join("out"), &o).unwrap();
        assert_eq!(fs::read(d.join("out/sub/src/x.c")).unwrap(), b"int x;");
        assert!(!d.join("out/sub/other").exists());
        assert!(!d.join("out/sub/y").exists());
        // absolute symlink is re-rooted with prefix stripped
        #[cfg(unix)]
        {
            let l = fs::read_link(d.join("out/sub/lnk")).unwrap();
            assert_eq!(l, d.join("out/sub/src/x.c"));
        }

        let mut o = ExtractOptions::default();
        o.rename_files.insert("other/y".into(), "renamed/z".into());
        extract(&d.join("x.tar.gz"), &d.join("out2"), &o).unwrap();
        assert_eq!(fs::read(d.join("out2/renamed/z")).unwrap(), b"y");
        assert!(!d.join("out2/other").exists());
    }

    #[test]
    fn strip_components() {
        let d = tmpdir("strip-comp");
        let mut t = Vec::new();
        tar_add(&mut t, "a/b/c.txt", b'0', b"c", 0o644, "");
        tar_add(&mut t, "a/top.txt", b'0', b"t", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("x.tar"), &t).unwrap();
        let mut o = ExtractOptions {
            strip_components: 1,
            ..Default::default()
        };
        extract(&d.join("x.tar"), &d.join("out"), &o).unwrap();
        assert_eq!(fs::read(d.join("out/b/c.txt")).unwrap(), b"c");
        assert_eq!(fs::read(d.join("out/top.txt")).unwrap(), b"t");
        o.strip_prefix = Some("a".into());
        assert!(extract(&d.join("x.tar"), &d.join("out3"), &o)
            .unwrap_err()
            .contains("Only one"));
    }

    #[test]
    fn prefix_not_found_message() {
        let d = tmpdir("prefix-nf");
        let mut t = Vec::new();
        tar_add(&mut t, "alpha/f", b'0', b"1", 0o644, "");
        tar_add(&mut t, "beta/g", b'0', b"1", 0o644, "");
        tar_add(&mut t, "rootfile", b'0', b"1", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("x.tar"), &t).unwrap();
        let o = ExtractOptions {
            strip_prefix: Some("nope".into()),
            ..Default::default()
        };
        let e = extract(&d.join("x.tar"), &d.join("out"), &o).unwrap_err();
        assert_eq!(
            e,
            "Prefix \"nope\" was given, but not found in the archive. Here are possible prefixes for this archive: \"alpha\", \"beta\"."
        );
        let mut t = Vec::new();
        tar_add(&mut t, "rootfile", b'0', b"1", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("y.tar"), &t).unwrap();
        let e = extract(&d.join("y.tar"), &d.join("out"), &o).unwrap_err();
        assert!(e.contains("We could not find any directory in this archive"));
    }

    #[test]
    fn path_traversal_matches_bazel_9_3_2_decompressors() {
        let d = tmpdir("traversal");
        let mut t = Vec::new();
        tar_add(&mut t, "../sibling.txt", b'0', b"x", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("x.tar"), &t).unwrap();
        extract(
            &d.join("x.tar"),
            &d.join("box1/out"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("box1/sibling.txt")).unwrap(), b"x");

        let mut t = Vec::new();
        tar_add(&mut t, "a/l", b'2', b"", 0o777, "../../etc/passwd");
        tar_end(&mut t);
        fs::write(d.join("y.tar"), &t).unwrap();
        // Tar symlinks to outside extraction root extract like real Bazel and do not error.
        extract(
            &d.join("y.tar"),
            &d.join("out2"),
            &ExtractOptions::default(),
        )
        .unwrap();
        #[cfg(unix)]
        assert!(fs::read_link(d.join("out2/a/l")).is_ok());

        // `a/../../b` normalises to `../b`
        let mut t = Vec::new();
        tar_add(&mut t, "a/../../b", b'0', b"y", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("z.tar"), &t).unwrap();
        extract(
            &d.join("z.tar"),
            &d.join("box3/out3"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("box3/b")).unwrap(), b"y");

        // absolute entry names are made relative
        let mut t = Vec::new();
        tar_add(&mut t, "/abs/f", b'0', b"x", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("w.tar"), &t).unwrap();
        extract(
            &d.join("w.tar"),
            &d.join("out4"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(d.join("out4/abs/f").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tar_iso8859_1_names_and_gnu_sparse_members() {
        let d = tmpdir("tar-latin1-sparse");
        let mut t = Vec::new();

        // 1. USTAR member with raw ISO-8859-1 byte 0xfc ('ü'), not valid UTF-8.
        let mut h1 = tar_header("x", b'0', 5, 0o644, "");
        h1[..9].copy_from_slice(b"f\xfcbar.txt");
        h1[9] = 0;
        h1[148..156].copy_from_slice(b"        ");
        let s1: u32 = h1.iter().map(|&b| b as u32).sum();
        h1[148..156].copy_from_slice(format!("{:06o}\0 ", s1).as_bytes());
        t.extend_from_slice(&h1);
        t.extend_from_slice(b"latin");
        t.extend(vec![0u8; 512 - 5]);

        // 2. GNU 'L' longname with ISO-8859-1 byte 0xe9 ('é').
        let mut ln = b"long_caf\xe9_".to_vec();
        ln.extend(std::iter::repeat_n(b'a', 110));
        ln.push(0);
        tar_add(&mut t, "././@LongLink", b'L', &ln, 0o644, "");
        tar_add(&mut t, "ignored", b'0', b"longlatin", 0o644, "");

        // 3. GNU oldgnu sparse member (typeflag 'S') with 6 chunks (4 inline + 2 in extension block).
        let chunks: [(usize, &[u8]); 6] = [
            (0, b"AA"),
            (100, b"BB"),
            (200, b"CC"),
            (300, b"DD"),
            (400, b"EE"),
            (1020, b"FF"),
        ];
        let realsize = 1024usize;
        let mut packed = Vec::new();
        for (_, bytes) in chunks {
            packed.extend_from_slice(bytes);
        }
        let mut hs = vec![0u8; 512];
        hs[..10].copy_from_slice(b"sparse.bin");
        hs[100..108].copy_from_slice(b"0000644\0");
        hs[108..116].copy_from_slice(b"0000000\0");
        hs[116..124].copy_from_slice(b"0000000\0");
        hs[124..136].copy_from_slice(format!("{:011o}\0", packed.len()).as_bytes());
        hs[136..148].copy_from_slice(b"00000000000\0");
        hs[148..156].copy_from_slice(b"        ");
        hs[156] = b'S';
        hs[257..265].copy_from_slice(b"ustar  \0");
        for (i, &(off, bytes)) in chunks[..4].iter().enumerate() {
            let base = 386 + i * 24;
            hs[base..base + 12].copy_from_slice(format!("{:011o}\0", off).as_bytes());
            hs[base + 12..base + 24].copy_from_slice(format!("{:011o}\0", bytes.len()).as_bytes());
        }
        hs[482] = 1; // isextended = true
        hs[483..495].copy_from_slice(format!("{:011o}\0", realsize).as_bytes());
        let ss: u32 = hs.iter().map(|&b| b as u32).sum();
        hs[148..156].copy_from_slice(format!("{:06o}\0 ", ss).as_bytes());
        t.extend_from_slice(&hs);

        let mut ext = vec![0u8; 512];
        for (i, &(off, bytes)) in chunks[4..].iter().enumerate() {
            let base = i * 24;
            ext[base..base + 12].copy_from_slice(format!("{:011o}\0", off).as_bytes());
            ext[base + 12..base + 24].copy_from_slice(format!("{:011o}\0", bytes.len()).as_bytes());
        }
        ext[504] = 0; // isextended = false
        t.extend_from_slice(&ext);

        t.extend_from_slice(&packed);
        t.extend(vec![0u8; (512 - packed.len() % 512) % 512]);
        tar_end(&mut t);

        fs::write(d.join("s.tar"), &t).unwrap();
        extract(&d.join("s.tar"), &d.join("out"), &ExtractOptions::default()).unwrap();

        assert_eq!(fs::read(d.join("out/fübar.txt")).unwrap(), b"latin");
        let expected_long = format!("long_café_{}", "a".repeat(110));
        assert_eq!(
            fs::read(d.join("out").join(expected_long)).unwrap(),
            b"longlatin"
        );
        let sparse_out = fs::read(d.join("out/sparse.bin")).unwrap();
        assert_eq!(sparse_out.len(), realsize);
        let mut expected_sparse = vec![0u8; realsize];
        for (off, bytes) in chunks {
            expected_sparse[off..off + bytes.len()].copy_from_slice(bytes);
        }
        assert_eq!(sparse_out, expected_sparse);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tar_pax_and_gnu_longname() {
        let d = tmpdir("tar-pax");
        let long = format!("dir/{}", "n".repeat(150));
        let mut t = Vec::new();
        // GNU long name
        let mut ln = long.clone().into_bytes();
        ln.push(0);
        tar_add(&mut t, "././@LongLink", b'L', &ln, 0o644, "");
        tar_add(&mut t, "truncated", b'0', b"gnu", 0o644, "");
        // pax path
        let rec = format!("path=pax/{}\n", "p".repeat(120));
        let full = format!("{} {}", (rec.len() + 3 + 1), rec);
        // length includes digits of itself: compute properly
        let mut n = rec.len() + 2;
        loop {
            let s = format!("{} {}", n, rec);
            if s.len() == n {
                break;
            }
            n = s.len();
        }
        let _ = full;
        let rec_full = format!("{} {}", n, rec);
        tar_add(&mut t, "PaxHeaders/x", b'x', rec_full.as_bytes(), 0o644, "");
        tar_add(&mut t, "short", b'0', b"pax", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("x.tar"), &t).unwrap();
        extract(&d.join("x.tar"), &d.join("out"), &ExtractOptions::default()).unwrap();
        assert_eq!(fs::read(d.join("out").join(&long)).unwrap(), b"gnu");
        assert_eq!(
            fs::read(d.join(format!("out/pax/{}", "p".repeat(120)))).unwrap(),
            b"pax"
        );
    }

    #[test]
    fn tar_bad_input() {
        let d = tmpdir("tar-bad");
        fs::write(d.join("x.tar"), vec![b'x'; 1024]).unwrap();
        let e = extract(&d.join("x.tar"), &d.join("out"), &ExtractOptions::default()).unwrap_err();
        assert!(
            e.contains("checksum") || e.contains("Invalid number"),
            "{}",
            e
        );
        // truncated data
        let mut t = Vec::new();
        t.extend(tar_header("f", b'0', 5000, 0o644, ""));
        t.extend(vec![0u8; 100]);
        fs::write(d.join("y.tar"), &t).unwrap();
        assert!(
            extract(&d.join("y.tar"), &d.join("out"), &ExtractOptions::default())
                .unwrap_err()
                .contains("Unexpected end")
        );
        // missing file
        assert!(extract(
            &d.join("nope.tar"),
            &d.join("out"),
            &ExtractOptions::default()
        )
        .is_err());
    }

    #[test]
    fn zip_extract_basic() {
        let d = tmpdir("zip-basic");
        let z = build_zip(&[
            ZE {
                name: "root/",
                data: b"",
                attr: 0o040755 << 16,
                deflate: false,
            },
            ZE {
                name: "root/a.txt",
                data: b"aaa",
                attr: 0o100644 << 16,
                deflate: true,
            },
            ZE {
                name: "root/run",
                data: b"#!/bin/sh",
                attr: 0o100755 << 16,
                deflate: false,
            },
            ZE {
                name: "root/ln",
                data: b"a.txt",
                attr: 0o120777 << 16,
                deflate: false,
            },
            ZE {
                name: "other/z",
                data: b"z",
                attr: 0o100644 << 16,
                deflate: false,
            },
        ]);
        fs::write(d.join("x.zip"), &z).unwrap();
        let o = ExtractOptions {
            strip_prefix: Some("root".into()),
            ..Default::default()
        };
        extract(&d.join("x.zip"), &d.join("out"), &o).unwrap();
        assert_eq!(fs::read(d.join("out/a.txt")).unwrap(), b"aaa");
        #[cfg(unix)]
        {
            assert!(
                fs::metadata(d.join("out/run"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o100
                    != 0
            );
            assert_eq!(
                fs::read_link(d.join("out/ln")).unwrap(),
                PathBuf::from("a.txt")
            );
        }
        assert!(!d.join("out/other").exists());
        // jar with forced type from odd name
        fs::write(d.join("blob.dat"), &z).unwrap();
        let o = ExtractOptions {
            archive_type: Some("jar".into()),
            ..Default::default()
        };
        extract(&d.join("blob.dat"), &d.join("out2"), &o).unwrap();
        assert!(d.join("out2/other/z").exists());
        // prefix error lists all
        let o = ExtractOptions {
            strip_prefix: Some("x".into()),
            ..Default::default()
        };
        let e = extract(&d.join("x.zip"), &d.join("out3"), &o).unwrap_err();
        assert!(e.contains("\"other\", \"root\"."), "{}", e);
    }

    #[test]
    fn zip_errors() {
        let d = tmpdir("zip-err");
        fs::write(d.join("x.zip"), b"hello world, not a zip file at all").unwrap();
        assert!(extract(&d.join("x.zip"), &d.join("o"), &ExtractOptions::default()).is_err());
        let mut z = build_zip(&[ZE {
            name: "f",
            data: b"data",
            attr: 0,
            deflate: false,
        }]);
        z[30 + 1 + 1] ^= 0xff; // corrupt data (offset 30 + name len 1 = data start 31)
        fs::write(d.join("y.zip"), &z).unwrap();
        // Java's ZipReader neither verifies CRCs nor sizes of stored entries, so a corrupt payload extracts.
        assert!(extract(&d.join("y.zip"), &d.join("o"), &ExtractOptions::default()).is_ok());
        let z = build_zip(&[ZE {
            name: "../f",
            data: b"data",
            attr: 0,
            deflate: false,
        }]);
        fs::write(d.join("z.zip"), &z).unwrap();
        extract(
            &d.join("z.zip"),
            &d.join("zbox/o"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("zbox/f")).unwrap(), b"data");
        // default perms when no unix attrs: 0o755 (ZipDecompressor.getPermissions)
        let z = build_zip(&[ZE {
            name: "plain",
            data: b"p",
            attr: 0,
            deflate: false,
        }]);
        fs::write(d.join("w.zip"), &z).unwrap();
        extract(&d.join("w.zip"), &d.join("o2"), &ExtractOptions::default()).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(d.join("o2/plain"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // Even with Unix made_by (3 << 8), zero high-16 mode defaults to 0o755.
        let mut z2 = build_zip(&[ZE {
            name: "u0",
            data: b"u",
            attr: 0,
            deflate: false,
        }]);
        // Patch made_by at central dir entry offset (find 0x02014b50 signature).
        let cd_pos = z2
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        z2[cd_pos + 4] = 0;
        z2[cd_pos + 5] = 3;
        fs::write(d.join("u0.zip"), &z2).unwrap();
        extract(
            &d.join("u0.zip"),
            &d.join("o_u0"),
            &ExtractOptions::default(),
        )
        .unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(d.join("o_u0/u0"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn zip_system_zip_with_real_deflate() {
        if !have("zip") || !have("unzip") {
            return;
        }
        let d = tmpdir("zip-sys");
        fs::create_dir_all(d.join("src/pkg")).unwrap();
        let text = "the quick brown fox jumps over the lazy dog\n".repeat(500);
        fs::write(d.join("src/pkg/big.txt"), &text).unwrap();
        fs::write(d.join("src/pkg/tool.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(d.join("src/pkg/tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("big.txt", d.join("src/pkg/sym")).unwrap();
        let st = Command::new("zip")
            .current_dir(d.join("src"))
            .args(["-q", "-r", "-y", "../a.zip", "pkg"])
            .status()
            .unwrap();
        assert!(st.success());
        let o = ExtractOptions {
            strip_prefix: Some("pkg".into()),
            ..Default::default()
        };
        extract(&d.join("a.zip"), &d.join("out"), &o).unwrap();
        assert_eq!(fs::read_to_string(d.join("out/big.txt")).unwrap(), text);
        assert!(
            fs::metadata(d.join("out/tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                != 0
        );
        assert_eq!(
            fs::read_link(d.join("out/sym")).unwrap(),
            PathBuf::from("big.txt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn tar_system_tar_gz_with_real_deflate() {
        if !have("gzip") {
            return;
        }
        let d = tmpdir("tar-sys");
        fs::create_dir_all(d.join("src/proj/sub")).unwrap();
        let text = "lorem ipsum dolor sit amet ".repeat(4000);
        fs::write(d.join("src/proj/sub/big"), &text).unwrap();
        fs::write(d.join("src/proj/exe"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(d.join("src/proj/exe"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("sub/big", d.join("src/proj/l")).unwrap();
        let st = Command::new("tar")
            .current_dir(d.join("src"))
            .args(["-czf", "../a.tar.gz", "proj"])
            .status();
        if !matches!(st, Ok(s) if s.success()) {
            return;
        }
        let o = ExtractOptions {
            strip_prefix: Some("proj".into()),
            ..Default::default()
        };
        extract(&d.join("a.tar.gz"), &d.join("out"), &o).unwrap();
        assert_eq!(fs::read_to_string(d.join("out/sub/big")).unwrap(), text);
        assert!(
            fs::metadata(d.join("out/exe"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                != 0
        );
        assert_eq!(
            fs::read_link(d.join("out/l")).unwrap(),
            PathBuf::from("sub/big")
        );
        // also with tgz name and a pax-format tar
        let st = Command::new("tar")
            .current_dir(d.join("src"))
            .args(["--format=pax", "-czf", "../b.tgz", "proj"])
            .status();
        if matches!(st, Ok(s) if s.success()) {
            extract(&d.join("b.tgz"), &d.join("out2"), &o).unwrap();
            assert_eq!(fs::read_to_string(d.join("out2/sub/big")).unwrap(), text);
        }
    }

    #[test]
    fn ar_extract() {
        let d = tmpdir("ar");
        let mut a = b"!<arch>\n".to_vec();
        let hdr = |name: &str, size: usize| {
            format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                name, 0, 0, 0, "100644", size
            )
            .into_bytes()
        };
        a.extend(hdr("debian-binary/", 4));
        a.extend_from_slice(b"2.0\n");
        a.extend(hdr("data.txt/", 3));
        a.extend_from_slice(b"abc\n"); // odd size padded
        fs::write(d.join("x.deb"), &a).unwrap();
        extract(&d.join("x.deb"), &d.join("out"), &ExtractOptions::default()).unwrap();
        assert_eq!(fs::read(d.join("out/debian-binary")).unwrap(), b"2.0\n");
        assert_eq!(fs::read(d.join("out/data.txt")).unwrap(), b"abc");
        fs::write(d.join("bad.ar"), b"junk").unwrap();
        assert!(extract(&d.join("bad.ar"), &d.join("o"), &ExtractOptions::default()).is_err());
    }

    #[test]
    fn bare_gz() {
        let d = tmpdir("gz");
        fs::write(d.join("file.txt.gz"), gzip_stored(b"payload")).unwrap();
        extract(
            &d.join("file.txt.gz"),
            &d.join("out"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("out/file.txt")).unwrap(), b"payload");

        // Gzip with FNAME in header
        let mut gz_fname = vec![0x1fu8, 0x8b, 0x08, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03];
        gz_fname.extend_from_slice(b"custom_name.txt\0");
        gz_fname.extend_from_slice(&[0x01, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o']);
        gz_fname.extend_from_slice(&crc32(b"hello").to_le_bytes());
        gz_fname.extend_from_slice(&(5u32).to_le_bytes());
        fs::write(d.join("single.gz"), &gz_fname).unwrap();
        extract(
            &d.join("single.gz"),
            &d.join("out_fname"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fs::read(d.join("out_fname/custom_name.txt")).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn deflate64_and_special_tar_entries() {
        // Test inflate64 on stored block
        let stored = [0x01, 0x05, 0x00, 0xfa, 0xff, b'w', b'o', b'r', b'l', b'd'];
        let (out, _) = inflate64(&stored).unwrap();
        assert_eq!(out, b"world");

        // Test tar with fifo (typeflag b'6') and char device (typeflag b'3')
        let d = tmpdir("special_tar");
        let mut t = Vec::new();
        tar_add(&mut t, "fifo_file", b'6', b"", 0o644, "");
        tar_add(&mut t, "chardev_file", b'3', b"", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("special.tar"), &t).unwrap();
        extract(
            &d.join("special.tar"),
            &d.join("out"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(d.join("out/fifo_file").is_file());
        assert!(d.join("out/chardev_file").is_file());
        assert_eq!(fs::read(d.join("out/fifo_file")).unwrap().len(), 0);
        assert_eq!(fs::read(d.join("out/chardev_file")).unwrap().len(), 0);
    }

    #[test]
    fn type_detection_and_errors() {
        assert_eq!(
            detect_kind(Path::new("/a/b.tar.gz")).unwrap(),
            ArchiveKind::TarGz
        );
        assert_eq!(detect_kind(Path::new("b.tgz")).unwrap(), ArchiveKind::TarGz);
        assert_eq!(detect_kind(Path::new("b.whl")).unwrap(), ArchiveKind::Zip);
        assert_eq!(detect_kind(Path::new("b.gz")).unwrap(), ArchiveKind::Gz);
        assert_eq!(detect_kind(Path::new("b.deb")).unwrap(), ArchiveKind::Ar);
        assert_eq!(
            detect_kind(Path::new("b.tar.xz")).unwrap(),
            ArchiveKind::TarXz
        );
        assert_eq!(
            detect_kind(Path::new("b.tzst")).unwrap(),
            ArchiveKind::TarZst
        );
        let e = detect_kind(Path::new("/x/foo.rar")).unwrap_err();
        assert!(e.starts_with("Expected a file with a .zip, .jar,"), "{}", e);
        assert!(e.ends_with(" or .7z suffix (got /x/foo.rar)"), "{}", e);
        let e = kind_for_type("rar").unwrap_err();
        assert!(e.starts_with("No decompressor found for type rar. Available types are: zip, jar,"));
        assert_eq!(kind_for_type("nupkg").unwrap(), ArchiveKind::Zip);
    }

    #[test]
    fn unsupported_codecs() {
        let d = tmpdir("unsup");
        for n in ["a.tar.br", "a.br"] {
            fs::write(d.join(n), b"x").unwrap();
            let e = extract(&d.join(n), &d.join("o"), &ExtractOptions::default()).unwrap_err();
            assert!(e.starts_with("Expected a file with"), "{}: {}", n, e);
        }
        let mut o = ExtractOptions {
            archive_type: Some("tar.br".into()),
            ..Default::default()
        };
        fs::write(d.join("blob"), b"x").unwrap();
        assert!(extract(&d.join("blob"), &d.join("o"), &o)
            .unwrap_err()
            .starts_with("No decompressor"));
        o.archive_type = Some("bogus".into());
        assert!(extract(&d.join("blob"), &d.join("o"), &o)
            .unwrap_err()
            .starts_with("No decompressor"));
    }

    #[test]
    fn bz2_and_tar_bz2_roundtrip() {
        if !have("bzip2") {
            return;
        }
        let d = tmpdir("bz2-test");
        let payload = b"hello bzip2 compressed payload with multiple repeats aaaaa bbbbb ccccc\n";
        let out = Command::new("sh")
            .arg("-c")
            .arg("printf 'hello bzip2 compressed payload with multiple repeats aaaaa bbbbb ccccc\\n' | bzip2 -c")
            .output()
            .unwrap();
        assert!(out.status.success());
        let bz2_data = out.stdout;

        let decompressed = crate::codecs::bunzip2(&bz2_data).unwrap();
        assert_eq!(decompressed, payload);

        fs::write(d.join("data.txt.bz2"), &bz2_data).unwrap();
        extract(
            &d.join("data.txt.bz2"),
            &d.join("out_single"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("out_single/data.txt")).unwrap(), payload);
    }

    #[test]
    fn xz_and_tar_xz_roundtrip() {
        if !have("xz") {
            return;
        }
        let d = tmpdir("xz-test");
        let payload =
            b"hello xz compressed payload with some repetitive strings 123456789 123456789\n";
        let out = Command::new("sh")
            .arg("-c")
            .arg("printf 'hello xz compressed payload with some repetitive strings 123456789 123456789\\n' | xz -c")
            .output()
            .unwrap();
        assert!(out.status.success());
        let xz_data = out.stdout;

        let decompressed = crate::codecs::xz_decompress(&xz_data).unwrap();
        assert_eq!(decompressed, payload);

        fs::write(d.join("data.txt.xz"), &xz_data).unwrap();
        extract(
            &d.join("data.txt.xz"),
            &d.join("out_single"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("out_single/data.txt")).unwrap(), payload);
    }

    #[test]
    fn zstd_and_tar_zst_roundtrip() {
        if !have("zstd") {
            return;
        }
        let d = tmpdir("zst-test");
        let payload = b"hello zstd raw block test\n";
        // Create an uncompressed zstd frame (or zstd -c)
        let out = Command::new("sh")
            .arg("-c")
            .arg("printf 'hello zstd raw block test\\n' | zstd -c")
            .output()
            .unwrap();
        if out.status.success() {
            let zst_data = out.stdout;
            let decompressed = crate::codecs::zstd_decompress(&zst_data).unwrap();
            assert_eq!(decompressed, payload);

            fs::write(d.join("data.txt.zst"), &zst_data).unwrap();
            extract(
                &d.join("data.txt.zst"),
                &d.join("out_single"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert_eq!(fs::read(d.join("out_single/data.txt")).unwrap(), payload);
        }
    }

    #[test]
    fn sevenz_extract_roundtrip() {
        if !have("7z") && !have("7za") {
            return;
        }
        let d = tmpdir("7z-test");
        let bin = if have("7z") { "7z" } else { "7za" };
        let src_file = d.join("test.txt");
        fs::write(&src_file, b"content inside 7z").unwrap();
        let archive_file = d.join("test.7z");
        let st = Command::new(bin)
            .arg("a")
            .arg(&archive_file)
            .arg(&src_file)
            .output()
            .unwrap();
        if st.status.success() {
            extract(&archive_file, &d.join("out_7z"), &ExtractOptions::default()).unwrap();
            assert_eq!(
                fs::read(d.join("out_7z/test.txt")).unwrap(),
                b"content inside 7z"
            );
        }
    }

    #[test]
    fn symlink_not_written_through() {
        // a symlink entry followed by a file below it must not write outside root
        let d = tmpdir("symlink-through");
        let mut t = Vec::new();
        tar_add(&mut t, "l", b'2', b"", 0o777, "sub");
        tar_add(&mut t, "l/f", b'0', b"data", 0o644, "");
        tar_end(&mut t);
        fs::write(d.join("x.tar"), &t).unwrap();
        // symlinks are created last, so `l` becomes a directory first -> conflict error
        let r = extract(&d.join("x.tar"), &d.join("out"), &ExtractOptions::default());
        assert!(r.is_err());
        assert!(!d.join("out/sub").exists());
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize("a/./b//c/"), vec!["a", "b", "c"]);
        assert_eq!(normalize("/a/b"), vec!["a", "b"]);
        assert_eq!(normalize("a/../b"), vec!["b"]);
        assert_eq!(normalize("../a"), vec!["..", "a"]);
        assert!(normalize("").is_empty());
    }

    #[test]
    fn pax_global_headers_hardlink_strip_prefix_and_concatenated_tar_xz() {
        let d = tmpdir("pax-global-concat");

        let pax_rec = |k: &str, v: &str| -> Vec<u8> {
            let body = format!("{k}={v}\n");
            let mut len = body.len() + 3;
            loop {
                let s = format!("{len} {body}");
                if s.len() == len {
                    return s.into_bytes();
                }
                len = s.len();
            }
        };

        // Global PAX header sets path="pkg/from_global.txt", then a second global PAX clears path="",
        // and local 'X' overrides path="pkg/from_upper_x.txt"; plus hardlink & symlink under strip_prefix="pkg".
        let mut t = Vec::new();
        tar_add(
            &mut t,
            "pax_global_header",
            b'g',
            &pax_rec("path", "pkg/from_global.txt"),
            0o644,
            "",
        );
        tar_add(&mut t, "ignored_name", b'0', b"global-1", 0o644, "");
        // Clear global path with empty value `path=\n`, then use Solaris/STAR 'X' local extended header.
        tar_add(
            &mut t,
            "pax_global_header",
            b'g',
            &pax_rec("path", ""),
            0o644,
            "",
        );
        tar_add(
            &mut t,
            "PaxHeader",
            b'X',
            &pax_rec("path", "pkg/sub/target.txt"),
            0o644,
            "",
        );
        tar_add(&mut t, "placeholder", b'0', b"hard-body", 0o644, "");
        // Hardlink linkname in tar is archive-root-relative ("pkg/sub/target.txt"), so strip_prefix="pkg"
        // resolves it against stripped entry paths without double-stripping linkname!
        tar_add(
            &mut t,
            "pkg/hardlink.txt",
            b'1',
            b"",
            0o644,
            "pkg/sub/target.txt",
        );
        #[cfg(unix)]
        tar_add(&mut t, "pkg/abs_sym", b'2', b"", 0o777, "/usr/bin/env");
        tar_end(&mut t);

        fs::write(d.join("pax.tar"), &t).unwrap();
        let opts = ExtractOptions {
            strip_prefix: Some("pkg".to_string()),
            ..Default::default()
        };
        extract(&d.join("pax.tar"), &d.join("out_pax"), &opts).unwrap();
        assert_eq!(
            fs::read(d.join("out_pax/from_global.txt")).unwrap(),
            b"global-1"
        );
        assert_eq!(
            fs::read(d.join("out_pax/hardlink.txt")).unwrap(),
            b"hard-body"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(d.join("out_pax/abs_sym")).unwrap(),
            d.join("out_pax/usr/bin/env"),
            "absolute symlink target must rebase under dest without stripping components"
        );

        // Concatenated XZ streams with 4-byte zero stream padding in a .tar.xz archive.
        if have("xz") {
            let mut tar_bytes = Vec::new();
            tar_add(&mut tar_bytes, "first.txt", b'0', b"part-one", 0o644, "");
            tar_add(&mut tar_bytes, "second.txt", b'0', b"part-two", 0o644, "");
            tar_end(&mut tar_bytes);
            let mid = 512 + 512; // split right between first file's blocks and second file's header
            let xz_compress_part = |chunk: &[u8], name: &str| -> Vec<u8> {
                let p = d.join(name);
                fs::write(&p, chunk).unwrap();
                let out = Command::new("xz").arg("-c").arg(&p).output().unwrap();
                assert!(out.status.success());
                out.stdout
            };
            let mut concat_xz = xz_compress_part(&tar_bytes[..mid], "part_one.bin");
            concat_xz.extend_from_slice(&[0, 0, 0, 0]); // 4-byte zero padding between streams
            concat_xz.extend_from_slice(&xz_compress_part(&tar_bytes[mid..], "part_two.bin"));
            fs::write(d.join("concat.tar.xz"), &concat_xz).unwrap();
            extract(
                &d.join("concat.tar.xz"),
                &d.join("out_xz"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert_eq!(fs::read(d.join("out_xz/first.txt")).unwrap(), b"part-one");
            assert_eq!(fs::read(d.join("out_xz/second.txt")).unwrap(), b"part-two");
        }

        // Cross-OS zip symlink entry with made_by OS = 0 (FAT/Windows) but Unix S_IFLNK mode in external attributes.
        #[cfg(unix)]
        {
            let target = b"real.txt";
            let mut z = Vec::new();
            // Local file header for "link.txt" -> "real.txt"
            z.extend_from_slice(&[0x50, 0x4b, 3, 4, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            z.extend_from_slice(&crc32(target).to_le_bytes());
            z.extend_from_slice(&(target.len() as u32).to_le_bytes());
            z.extend_from_slice(&(target.len() as u32).to_le_bytes());
            z.extend_from_slice(&(8u16).to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(b"link.txt");
            z.extend_from_slice(target);
            let cd_off = z.len();
            // Central directory header with made_by = 20 (OS = 0, non-Unix!) and eattr = 0o120777 << 16
            z.extend_from_slice(&[0x50, 0x4b, 1, 2, 20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            z.extend_from_slice(&crc32(target).to_le_bytes());
            z.extend_from_slice(&(target.len() as u32).to_le_bytes());
            z.extend_from_slice(&(target.len() as u32).to_le_bytes());
            z.extend_from_slice(&(8u16).to_le_bytes());
            z.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            z.extend_from_slice(&(0o120777u32 << 16).to_le_bytes());
            z.extend_from_slice(&0u32.to_le_bytes());
            z.extend_from_slice(b"link.txt");
            let cd_size = z.len() - cd_off;
            z.extend_from_slice(&[0x50, 0x4b, 5, 6, 0, 0, 0, 0, 1, 0, 1, 0]);
            z.extend_from_slice(&(cd_size as u32).to_le_bytes());
            z.extend_from_slice(&(cd_off as u32).to_le_bytes());
            z.extend_from_slice(&[0, 0]);
            fs::write(d.join("sym.zip"), &z).unwrap();
            extract(
                &d.join("sym.zip"),
                &d.join("out_zip"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert_eq!(
                fs::read_link(d.join("out_zip/link.txt")).unwrap(),
                PathBuf::from("real.txt")
            );
        }
    }
}

/// Name of a Bazel-style scratch directory (`temp<random digits>`) inside a repository directory.
pub fn java_temp_dir_name() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0) as u64;
    format!(
        "temp{}",
        1_000_000_000_000_000_000u64
            + (n.wrapping_mul(6364136223846793005) % 8_000_000_000_000_000_000u64)
    )
}

/// Frames an extraction error the way Bazel reports a failed `ctx.download_and_extract` call made by
/// `http.bzl:203:45` (`_http_archive_impl`): located traceback, `Error in download_and_extract: ...`
/// and the `java.io.IOException: Error extracting <archive> to <dir>: <msg>` text.
pub fn bazel_http_archive_extract_failure(
    output_base: &Path,
    canonical: &str,
    archive: &Path,
    err: &str,
) -> String {
    let prefix = format!("{}: ", archive.display());
    let msg = err.strip_prefix(&prefix).unwrap_or(err);
    let body = if msg.starts_with("Expected a file with a ")
        || msg.starts_with("No decompressor found for type ")
    {
        msg.to_string()
    } else {
        let dir = archive
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        format!(
            "java.io.IOException: Error extracting {} to {}: {}",
            archive.display(),
            dir,
            java_message(msg)
        )
    };
    frame_native_failure(output_base, canonical, "http_archive", &body)
}

/// Frames an error raised through `frames` of Bazel's repo `.bzl` files (`(file, line, column, function, source
/// line)`, outermost first); `call` is the builtin named in the final `Error in <call>: <msg>` line.
pub fn frame_repo_bzl_failure(
    output_base: &Path,
    canonical: &str,
    frames: &[(&str, u32, u32, &str, &str)],
    call: &str,
    msg: &str,
) -> String {
    let base = output_base.join("external/bazel_tools/tools/build_defs/repo");
    let last = frames.last().expect("at least one frame");
    let mut tb = String::new();
    for (file, line, col, func, snippet) in frames {
        let _ = write!(
            tb,
            "\tFile \"{}\", line {line}, column {col}, in {func}\n\t\t{snippet}\n",
            base.join(file).display()
        );
    }
    let located = format!(
        "{}:{}:{}: Traceback (most recent call last):\n{tb}Error in {call}: {msg}\n",
        base.join(last.0).display(),
        last.1,
        last.2
    );
    crate::fetch::frame_traceback_error(&located, canonical).unwrap_or_else(|| msg.to_string())
}

/// Frames a `fail(msg)` raised from `http.bzl` (frames are `(line, column, function, source line)`, outermost first).
pub fn frame_http_fail(
    output_base: &Path,
    canonical: &str,
    frames: &[(u32, u32, &str, &str)],
    msg: &str,
) -> String {
    let http = output_base
        .join("external/bazel_tools/tools/build_defs/repo/http.bzl")
        .display()
        .to_string();
    let last = frames.last().expect("at least one frame");
    let mut tb = String::new();
    for (line, col, func, snippet) in frames {
        let _ = write!(
            tb,
            "\tFile \"{http}\", line {line}, column {col}, in {func}\n\t\t{snippet}\n"
        );
    }
    let located = format!(
        "{http}:{}:{}: Traceback (most recent call last):\n{tb}Error in fail: {msg}\n",
        last.0, last.1
    );
    crate::fetch::frame_traceback_error(&located, canonical).unwrap_or_else(|| msg.to_string())
}

/// Frames `body` (the text after `Error in <call>: `) as the Starlark traceback Bazel 9.3.2 prints when the
/// `http.bzl` implementation of `rule` (`http_archive`, `http_file` or `http_jar`) fails inside `ctx.download*`.
pub fn frame_native_failure(output_base: &Path, canonical: &str, rule: &str, body: &str) -> String {
    let (line, col, func, snippet, call) = match rule {
        "http_file" => (
            255,
            33,
            "_http_file_impl",
            "download_info = ctx.download(",
            "download",
        ),
        "http_jar" => (
            292,
            33,
            "_http_jar_impl",
            "download_info = ctx.download(",
            "download",
        ),
        _ => (
            203,
            45,
            "_http_archive_impl",
            "download_info = ctx.download_and_extract(",
            "download_and_extract",
        ),
    };
    let http = output_base
        .join("external/bazel_tools/tools/build_defs/repo/http.bzl")
        .display()
        .to_string();
    let located = format!(
        "{http}:{line}:{col}: Traceback (most recent call last):\n\tFile \"{http}\", line {line}, column {col}, in {func}\n\t\t{snippet}\nError in {call}: {body}\n"
    );
    crate::fetch::frame_traceback_error(&located, canonical).unwrap_or_else(|| body.to_string())
}

/// Maps Zel's codec error text onto the Java exception message Bazel would report.
pub fn java_message(msg: &str) -> String {
    const NULL: &str = "null";
    let exact: &[(&str, &str)] = &[
        // gzip (commons-compress GzipCompressorInputStream)
        ("Not in gzip format", "Input is not in the .gz format"),
        (
            "Invalid gzip header: reserved flags set",
            "Reserved flags are set in the .gz header",
        ),
        (
            "Gzip CRC32 mismatch",
            "Gzip-compressed data is corrupt (CRC32 error)",
        ),
        (
            "Gzip ISIZE mismatch",
            "Gzip-compressed data is corrupt(uncompressed size mismatch)",
        ),
        ("Unexpected end of gzip header", NULL),
        ("Unexpected end of deflate stream", NULL),
        ("Unexpected end of gzip trailer", NULL),
        // bzip2
        (
            "Not a bzip2 archive (missing BZh header)",
            "Stream is not in the BZip2 format",
        ),
        ("Unexpected end of bzip2 stream", "Unexpected end of stream"),
        (
            "Ran out of selectors during run",
            "Unexpected end of stream",
        ),
        (
            "Huffman length out of range (1..20)",
            "Corrupted input, zvec value negative",
        ),
        ("bzip2 stream CRC mismatch", "BZip2 CRC error"),
        // tar (commons-compress TarArchiveInputStream)
        (
            "Bad tar header checksum: not a valid tar archive",
            "Corrupted TAR archive.",
        ),
        ("Unexpected end of tar archive", "Truncated TAR archive"),
        // xz (xz-java via XZCompressorInputStream)
        (
            "Not an XZ archive (missing header magic)",
            "Input is not in the XZ format",
        ),
        (
            "XZ stream header CRC32 mismatch",
            "XZ Stream Header is corrupt",
        ),
        (
            "XZ block header CRC32 mismatch",
            "XZ Block Header is corrupt",
        ),
        (
            "XZ block CRC32 check failed",
            "Integrity check (CRC32) does not match",
        ),
        (
            "XZ block CRC64 check failed",
            "Integrity check (CRC64) does not match",
        ),
        (
            "XZ block SHA-256 check failed",
            "Integrity check (SHA-256) does not match",
        ),
        ("XZ stream header truncated", NULL),
        (
            "XZ Stream Footer CRC32 mismatch",
            "XZ Stream Footer is corrupt",
        ),
        ("XZ bad Stream Footer magic", "XZ Stream Footer is corrupt"),
        ("XZ Stream Footer truncated", NULL),
        ("XZ index truncated", NULL),
        ("XZ stream truncated (missing index)", NULL),
        ("XZ varint truncated", NULL),
        ("XZ varint not minimal", "Compressed data is corrupt"),
        ("Zstd content checksum truncated", "Truncated source"),
        ("Zstd skippable frame truncated", "Truncated source"),
        ("Zstd reserved block type", "Data corruption detected"),
        ("Selector index out of range", "Unexpected end of stream"),
        ("orig_ptr out of range in bzip2 block", "Stream corrupted"),
        ("XZ block header truncated", NULL),
        ("XZ block truncated", NULL),
        ("XZ input is empty", NULL),
        ("LZMA2 data truncated", NULL),
        (
            "LZMA2 data corrupt (chunk not fully consumed)",
            "Compressed data is corrupt",
        ),
        // zstd (zstd-jni)
        (
            "Not a zstd archive (bad magic number)",
            "Unknown frame descriptor",
        ),
        ("Zstd: unknown frame magic", "Unknown frame descriptor"),
        ("Zstd frame header truncated", "Truncated source"),
        ("Truncated block data", "Truncated source"),
        (
            "Zstd frame header has reserved bit set",
            "Unsupported frame parameter",
        ),
        (
            "Zstd content checksum mismatch",
            "Restored data doesn't match checksum",
        ),
        // 7z (commons-compress SevenZFile)
        ("not a 7z archive (bad magic)", "Bad 7z signature"),
        (
            "7z start header CRC mismatch",
            "Checksum verification failed",
        ),
        ("7z header CRC mismatch", "NextHeader CRC-32 mismatch"),
    ];
    for (k, v) in exact {
        if msg == *k {
            return v.to_string();
        }
    }
    if let Some(m) = msg.strip_prefix("Unsupported gzip compression method ") {
        return format!("Unsupported compression method {m} in the .gz header");
    }
    if msg.starts_with("Invalid deflate stream") {
        return "Gzip-compressed data is corrupt".to_string();
    }
    if msg.starts_with("Invalid number in tar header") || msg.starts_with("Bad tar header") {
        return "Corrupted TAR archive.".to_string();
    }
    if msg.starts_with("Invalid bzip2 block size") {
        return "BZip2 block size is invalid".to_string();
    }
    if msg.starts_with("Bad bzip2 block magic") {
        return "Bad block header".to_string();
    }
    if msg.starts_with("bzip2 block CRC mismatch") {
        return "BZip2 CRC error".to_string();
    }
    if msg.starts_with("LZMA ") || msg.starts_with("LZMA2 ") {
        return "Compressed data is corrupt".to_string();
    }
    if msg.starts_with("Invalid zstd match offset")
        || msg.starts_with("Zstd Huffman")
        || msg.starts_with("Zstd sequence")
    {
        return "Data corruption detected".to_string();
    }
    msg.to_string()
}

#[cfg(test)]
mod corrupt_tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("zel-corrupt-test-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn java_error_texts_and_zip_eocd_rule() {
        assert_eq!(
            java_message("Gzip CRC32 mismatch"),
            "Gzip-compressed data is corrupt (CRC32 error)"
        );
        assert_eq!(java_message("Unexpected end of deflate stream"), "null");
        assert_eq!(
            java_message("Unsupported gzip compression method 12"),
            "Unsupported compression method 12 in the .gz header"
        );
        let d = tmpdir("zip-tail");
        let mut z = minimal_zip();
        fs::write(d.join("a.zip"), &z).unwrap();
        assert!(extract(&d.join("a.zip"), &d.join("o1"), &ExtractOptions::default()).is_ok());
        z.push(0);
        fs::write(d.join("b.zip"), &z).unwrap();
        let e = extract(&d.join("b.zip"), &d.join("o2"), &ExtractOptions::default()).unwrap_err();
        assert!(
            e.contains("is malformed. It does not contain an end of central directory record."),
            "{e}"
        );
        // 7z: too short for the start header -> Java's EOFException (message null)
        fs::write(d.join("c.7z"), b"7z\xbc\xaf\x27\x1c\0\x04\0\0\0\0").unwrap();
        let e = extract(&d.join("c.7z"), &d.join("o3"), &ExtractOptions::default()).unwrap_err();
        assert!(e.ends_with(": null"), "{e}");
    }

    #[test]
    fn zip64_eocd_cd_size_sentinel_and_bad_locator_fallback() {
        let d = tmpdir("zip64-sentinel");
        let base = minimal_zip();
        let eocd = find_zip_eocd(&base).unwrap();
        let cd_sz = u32le(&base, eocd + 12).unwrap() as u64;
        let cd_off = u32le(&base, eocd + 16).unwrap() as u64;

        // Archive with ONLY cd_size == 0xFFFF_FFFF in classic EOCD and real values in Zip64 EOCD.
        let mut z64 = base[..eocd].to_vec();
        let z64_pos = z64.len() as u64;
        z64.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
        z64.extend_from_slice(&44u64.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&1u64.to_le_bytes());
        z64.extend_from_slice(&1u64.to_le_bytes());
        z64.extend_from_slice(&cd_sz.to_le_bytes());
        z64.extend_from_slice(&cd_off.to_le_bytes());
        // Zip64 EOCD Locator
        z64.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&z64_pos.to_le_bytes());
        z64.extend_from_slice(&1u32.to_le_bytes());
        // Classic EOCD with ONLY cd_size == 0xFFFF_FFFF
        z64.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 1, 0, 1, 0]);
        z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        z64.extend_from_slice(&(cd_off as u32).to_le_bytes());
        z64.extend_from_slice(&[0, 0]);

        fs::write(d.join("z64.zip"), &z64).unwrap();
        extract(
            &d.join("z64.zip"),
            &d.join("out1"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("out1/f")).unwrap(), b"data");

        // Bogus Zip64 locator pointing past EOF must be ignored rather than failing Zip32 read.
        let mut bogus = base[..eocd].to_vec();
        bogus.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        bogus.extend_from_slice(&0u32.to_le_bytes());
        bogus.extend_from_slice(&u64::MAX.to_le_bytes());
        bogus.extend_from_slice(&1u32.to_le_bytes());
        bogus.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06, 0xFF, 0xFF, 0, 0, 1, 0, 1, 0]);
        bogus.extend_from_slice(&(cd_sz as u32).to_le_bytes());
        bogus.extend_from_slice(&(cd_off as u32).to_le_bytes());
        bogus.extend_from_slice(&[0, 0]);

        fs::write(d.join("bogus.zip"), &bogus).unwrap();
        extract(
            &d.join("bogus.zip"),
            &d.join("out2"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(fs::read(d.join("out2/f")).unwrap(), b"data");
    }

    #[test]
    fn symlinks_become_copies_when_symlinks_are_unavailable() {
        let d = tmpdir("symlink-copies");
        let outside = tmpdir("symlink-copies-outside");
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        // `bin/../../<name>` really exists, so only the confinement check keeps it out.
        let sibling = d.parent().unwrap().join("symlink-copies-sibling.txt");
        fs::write(&sibling, "sibling").unwrap();
        fs::create_dir_all(d.join("bin")).unwrap();
        fs::write(d.join("bin/llvm.exe"), "tool").unwrap();
        fs::create_dir_all(d.join("lib/real")).unwrap();
        fs::write(d.join("lib/real/a.txt"), "a").unwrap();
        fs::write(d.join("lib/real/b.txt"), "b").unwrap();
        // A link inside a linked directory, whose own target only exists after the first pass.
        let abs_secret = outside.join("secret.txt").to_string_lossy().into_owned();
        materialize_symlinks_as_copies(
            &d,
            vec![
                // A link to another link is only resolvable on a later pass.
                (d.join("bin/llvm-cov.exe"), "llvm-ar.exe".to_string()),
                (d.join("bin/llvm-ar.exe"), "llvm.exe".to_string()),
                // The directory link must wait for the link inside it.
                (d.join("lib/dirlink"), "real".to_string()),
                (d.join("lib/real/c.txt"), "b.txt".to_string()),
                (d.join("bin/dangling.exe"), "missing.exe".to_string()),
                // Unsafe targets are never copied.
                (
                    d.join("bin/escape.txt"),
                    "../../symlink-copies-sibling.txt".to_string(),
                ),
                (d.join("bin/absolute.txt"), abs_secret),
                (d.join("lib/self"), ".".to_string()),
                (d.join("lib/up"), "..".to_string()),
            ],
        );
        assert_eq!(fs::read(d.join("bin/llvm-ar.exe")).unwrap(), b"tool");
        assert_eq!(fs::read(d.join("bin/llvm-cov.exe")).unwrap(), b"tool");
        assert_eq!(fs::read(d.join("lib/dirlink/a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(d.join("lib/dirlink/c.txt")).unwrap(), b"b");
        assert!(!d.join("bin/dangling.exe").exists());
        assert!(!d.join("bin/escape.txt").exists());
        assert!(!d.join("bin/absolute.txt").exists());
        assert!(!d.join("lib/self").exists());
        assert!(!d.join("lib/up").exists());
        // An absolute target is fine when it lies inside the extraction root.
        materialize_symlinks_as_copies(
            &d,
            vec![(
                d.join("bin/abs-inside.exe"),
                d.join("bin/llvm.exe").to_string_lossy().into_owned(),
            )],
        );
        assert_eq!(fs::read(d.join("bin/abs-inside.exe")).unwrap(), b"tool");
        let _ = fs::remove_file(&sibling);
    }

    #[test]
    fn deprefix_relative_and_absolute_symlink_targets() {
        let root = Path::new("/extract/root");
        let prefix = vec!["foo".to_string()];
        assert_eq!(
            maybe_deprefix_symlink("foo/bar/baz.h", &prefix, 0, root),
            "bar/baz.h"
        );
        assert_eq!(maybe_deprefix_symlink("foo/a/../b", &prefix, 0, root), "b");
        assert_eq!(
            maybe_deprefix_symlink("../sibling", &prefix, 0, root),
            "../sibling"
        );
        assert_eq!(
            maybe_deprefix_symlink("/foo/include/hdr.h", &prefix, 0, root),
            "/extract/root/include/hdr.h"
        );
        let win_root = Path::new(r"C:\extract\root\");
        assert_eq!(
            maybe_deprefix_symlink("/foo/include/hdr.h", &prefix, 0, win_root),
            "C:/extract/root/include/hdr.h"
        );
    }
}

#[cfg(test)]
fn minimal_zip() -> Vec<u8> {
    // one stored entry "f" = "data"
    let mut z = Vec::new();
    z.extend_from_slice(&[0x50, 0x4b, 3, 4, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    z.extend_from_slice(&crc32(b"data").to_le_bytes());
    z.extend_from_slice(&4u32.to_le_bytes());
    z.extend_from_slice(&4u32.to_le_bytes());
    z.extend_from_slice(&[1, 0, 0, 0]);
    z.extend_from_slice(b"f");
    z.extend_from_slice(b"data");
    let cd = z.len();
    z.extend_from_slice(&[0x50, 0x4b, 1, 2, 20, 3, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    z.extend_from_slice(&crc32(b"data").to_le_bytes());
    z.extend_from_slice(&4u32.to_le_bytes());
    z.extend_from_slice(&4u32.to_le_bytes());
    z.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    z.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
    z.extend_from_slice(&0u32.to_le_bytes());
    z.extend_from_slice(b"f");
    let cd_size = z.len() - cd;
    z.extend_from_slice(&[0x50, 0x4b, 5, 6, 0, 0, 0, 0, 1, 0, 1, 0]);
    z.extend_from_slice(&(cd_size as u32).to_le_bytes());
    z.extend_from_slice(&(cd as u32).to_le_bytes());
    z.extend_from_slice(&[0, 0]);
    z
}
