//! Benchmarks for action-key computation (`Action.computeKey`), which runs for every action on
//! every build, over small and large (many-input, long command line) actions.
//!
//! Run with `cargo bench -p zel-exec --bench action_key`.

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use zel_exec::action_cache::{ActionKeyParts, CompactPersistentActionCache};

fn parts(inputs: usize, args: usize) -> ActionKeyParts {
    ActionKeyParts {
        mnemonic: "CppCompile".into(),
        kind: zel_exec::action_cache::ActionKind::Spawn,
        command_line: std::iter::once("gcc".to_string())
            .chain((0..args).map(|i| format!("-DFLAG_{i}=value_{i}")))
            .collect(),
        env: (0..8)
            .map(|i| (format!("VAR_{i}"), format!("v{i}")))
            .collect(),
        inherited_env: vec!["PATH".into(), "HOME".into()],
        unset_env: vec!["LD_LIBRARY_PATH".into()],
        execution_info: [("supports-workers".to_string(), "1".to_string())].into(),
        input_paths: (0..inputs)
            .map(|i| format!("bazel-out/k8-fastbuild/bin/pkg/sub/header_{i}.h"))
            .collect(),
        output_paths: vec!["bazel-out/k8-fastbuild/bin/pkg/a.o".into()],
        remote_cache_enabled: true,
        remote_default_exec_properties: [("OSFamily".to_string(), "Linux".to_string())].into(),
        payload: vec![0; 256],
        action_execution_salt: String::new(),
        path_mapping_guid: None,
    }
}

fn action_key(c: &mut Criterion) {
    let cache = CompactPersistentActionCache::new();
    let mut group = c.benchmark_group("compute_action_key");
    for (name, inputs, args) in [("small", 3, 4), ("medium", 100, 50), ("large", 2000, 400)] {
        let p = parts(inputs, args);
        group.bench_function(name, |b| b.iter(|| cache.compute_action_key(black_box(&p))));
    }
    group.finish();
}

criterion_group!(benches, action_key);
criterion_main!(benches);
