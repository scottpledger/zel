# Classification of `dyn` trait injection (issue #329)

Survey of `Arc<dyn …>` / `Box<dyn …>` / `&dyn …` uses in non-vendored crates, with the
decision for each group. Counts are uses of `dyn Trait` / `impl … for` blocks (tests included)
and were taken with `grep` on the tree at the time of writing; treat them as orders of magnitude.

## Keep `dyn`: several real implementations or runtime selection

| Trait | Uses | Impls | Why `dyn` stays |
| --- | ---: | ---: | --- |
| `FileSystem` | 284 | 8 | Local, remote, recording, in-memory and overlay file systems are chosen at runtime. |
| `SkyValue` | 61 | 16 | The evaluator stores heterogeneous values; a closed enum would force every crate to depend on every value type. `as_any`/`eq_value` boilerplate is gone (#637). |
| `SkyFunction` | 8 | 23 | Open registry keyed by function name. |
| `DepResolver` | 44 | 8 | Production resolver plus analysis-time wrappers (aspects, transitions, caching) layered on one another. |
| `TestFilter`, `DiffAwareness`, `Connector`, `CallCredentialsProvider`, `BuildEventTransport`, `SpawnRunner`, `RepoResolver`, `RepoSpecProvider`, `ExtensionInfoProvider`, `FingerprintValueStore`, `RemoteDownloader`, `RepoRemoteExecutor` | 3–14 each | 3–15 | Selected by flags or environment (BES transports, spawn strategies, credential sources, diff awareness per platform). |
| `Write`, `Read`, `BufRead`, `Iterator`, `Fn*` | n/a | n/a | Standard-library trait objects at genuine dynamic-dispatch points (callbacks, output sinks). |

## Keep `dyn`: layering seam (the implementation lives in a downstream crate)

These have one production implementation but exist so a lower crate does not depend on a higher
one. Removing the trait would create a dependency cycle, so they stay unless the crates are merged.

| Trait | Declared in | Implemented in |
| --- | --- | --- |
| `PackageCache` | zel-packages | zel-skyframe (`SkyframePackageCache`) |
| `AnalysisCache` | zel-rules | zel-skyframe (`SkyValueRetriever`) |
| `ActionRunner` | zel-skyframe | injected by zel-server (fakes in tests) |
| `FileStateProvider` | zel-skyframe serialization | zel-skyframe (`FileSystemStateProvider`) |

## Candidates to replace with a concrete type or generic (follow-ups)

| Trait | Notes |
| --- | --- |
| `EventHandler` (zel-events) | One production implementation (`UiEventHandler`); handlers are stored as `Vec<Arc<dyn EventHandler>>`. Keep while tests register recording handlers. |
| `CustomMergeStrategy` (zel-util `singlejar`) | One implementation (`ConcatenateStrategy`); could become an enum. |
| `Debugger` (zel-starlark) | One implementation (`ThreadDebugger`); only used behind a global. |
| `UiClock`, `OutErr`, `Clock` | Used for test fakes; consider a plain function or generic with `#[cfg(test)]` fakes. |

## Not in scope here

- `Arc<dyn Any + Send + Sync>` in `zel-util::serialization` is the codec's typed dependency
  registry (Bazel's `ObjectCodecRegistry` dependencies). It is an open extension point keyed by
  `TypeId` and stays.
- The type-keyed service locator in `cc_features` that the issue mentions no longer exists.

## Done

- `SkyValue` blanket `AsAny`, `sky_eq` and typed `downcast_ref` (#637).
