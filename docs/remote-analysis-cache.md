# Remote analysis cache (Skycache)

`--experimental_remote_analysis_cache_mode={upload,download,dump_upload_manifest_only,off}` with
`--experimental_remote_analysis_cache=<store>` stores analyzed configured targets by fingerprint
so a later build, possibly in another checkout or on another machine, restores them instead of
re-running analysis. The design follows Bazel's `lib/skyframe/serialization` package.

| Bazel | zel |
| --- | --- |
| `ObjectCodec`, `@AutoCodec`, `SerializationContext` | `zel_util::serialization` (`Encode`/`Decode`, `Writer`/`Reader`, `auto_codec!`); each crate implements the codecs for its own types |
| `FingerprintValueStore` | `zel_skyframe::serialization::FingerprintValueStore`: in-memory, directory, and REAPI (`grpc://`, `grpcs://`: blob in the CAS plus an Action Cache entry keyed by the fingerprint) |
| `FrontierNodeVersion` | `zel_skyframe::FrontierNodeVersion`, mixed into every key together with the wire `FORMAT_VERSION` |
| `FrontierSerializer` | `FrontierSerializer`: uploads every analyzed configured target outside `--experimental_active_directories` |
| `SkyValueRetriever` | `SkyValueRetriever`: installed in `TargetResolver::analyze` before a target is analyzed; restores the whole dependency closure, dependencies first |
| `FileDependencySerializer` / `VersionedChangesValidator` | each entry records the file and directory-listing states of the packages it depends on and is validated against the current file system on retrieval |
| `RemoteAnalysisCacheStatistics` | reported in the BEP `BuildMetrics` |

## Differences and limits

* Granularity is one entry per configured target, keyed by `(label, configuration cache key)`.
* The workspace path is not part of the version fingerprint, so entries are shared across
  checkouts. This assumes analysis results do not embed absolute workspace paths; dependency file
  paths are stored relative to the workspace or `<output_base>/external`.
* Values with no codec are skipped on upload and fall back to normal analysis: user-defined
  function values, deferred args, and a few host objects (for example `constraint_collection`).
  `--serialized_frontier_profile=<file>` writes what was uploaded and why nodes were skipped.
* Builds that apply aspects upload nothing.
* `async_*` and `bidi` modes, `--experimental_remote_analysis_cache_concurrency`/`_deadline` and
  the analysis cache service flags are not implemented; `upload` and `download` are synchronous.
* BEP counters: hits and misses count retrieval lookups; the `analysis_cache_*` counters mirror
  the value store counters because both use the same store.
