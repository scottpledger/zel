//! Raw decompressors reachable from untrusted downloads. They must return errors, never
//! panic or allocate without bound.
#![no_main]

use libfuzzer_sys::fuzz_target;
use zel_bzlmod::archive::{gunzip, inflate_limit, inflate64_limit};
use zel_bzlmod::codecs::{bz2, xz, zstd};

const LIMIT: usize = 64 << 20;

fuzz_target!(|data: &[u8]| {
    let Some((&sel, body)) = data.split_first() else {
        return;
    };
    match sel % 7 {
        0 => drop(gunzip(body)),
        1 => drop(inflate_limit(body, LIMIT)),
        2 => drop(inflate64_limit(body, LIMIT)),
        3 => drop(xz::xz_decompress(body)),
        4 => drop(xz::xz_decompress_concatenated(body)),
        5 => drop(bz2::bunzip2(body)),
        _ => drop(zstd::zstd_decompress(body)),
    }
});
