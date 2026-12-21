//! Benchmarks for the digest primitives behind action keys, cache keys and output digests.
//!
//! Run with `cargo bench -p zel-util`.

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use std::hint::black_box;
use zel_util::{blake3, md5, sha1, sha256, sha512};

fn digests(c: &mut Criterion) {
    for &size in &[64usize, 4 * 1024, 1024 * 1024] {
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut group = c.benchmark_group(format!("digest/{size}"));
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function("md5", |b| b.iter(|| md5::digest(black_box(&data))));
        group.bench_function("sha1", |b| b.iter(|| sha1::digest(black_box(&data))));
        group.bench_function("sha256", |b| b.iter(|| sha256::digest(black_box(&data))));
        group.bench_function("sha256_tree", |b| {
            b.iter(|| sha256::tree_digest(black_box(&data)))
        });
        group.bench_function("sha512", |b| b.iter(|| sha512::digest(black_box(&data))));
        group.bench_function("blake3", |b| b.iter(|| blake3::digest(black_box(&data))));
        group.bench_function("sha256_hex", |b| {
            b.iter(|| sha256::hex_digest(black_box(&data)))
        });
        group.finish();
    }
}

criterion_group!(benches, digests);
criterion_main!(benches);
