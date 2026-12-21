# Unhonored Bazel Flags in Zel

All 1,114+ command options and 47 startup options from Bazel are registered, typed, and parsed by `zel-options` with full schema fidelity. Unknown flags are rejected with exit code 2 and spellchecking suggestions.

However, certain flags are not yet honored by other subsystems in Zel (e.g. execution, sandboxing, remote caching, Skyframe, rule providers). They are parsed and stored in `ParsedCommandOptions.parsed_options` and `StartupOptions.parsed_options`, but are currently inert in downstream execution.

Below is the comprehensive audit and registry of unhonored flags by subsystem.

---

> **Re-audited against `main` after PRs #7–#51 (issue #66).** Each flag below was checked by looking for a reader outside
> `zel-options`. Flags that used to be listed here and are now honored are named in the "Honored" paragraphs. Gaps that remain
> are listed under "Unhonored".

## 1. Startup & Server Lifecycle Options

Honored: `--batch`, `--output_base`, `--output_user_root`, `--install_base`, `--quiet`, `--ignore_all_rc_files`, `--system_rc`,
`--workspace_rc`, `--home_rc`, `--bazelrc`, `--max_idle_secs`, `--invocation_policy`, `--batch_cpu_scheduling`, `--io_nice_level`,
`--macos_qos_class`, `--block_for_lock`, `--client_debug`, `--command_port`, `--connect_timeout_secs`, `--local_startup_timeout_secs`,
`--digest_function`, `--experimental_cgroup_parent`, `--experimental_run_in_user_cgroup`, `--failure_detail_out`,
`--idle_server_tasks`, `--lock_install_base`, `--option_sources`, `--preemptible`, `--product_name`, `--server_jvm_out`,
`--shutdown_on_low_sys_mem`, `--unlimit_coredumps`, `--unix_digest_hash_attribute_name` (hex digest read from the xattr, `LocalFileSystem::get_fast_digest`), `--windows_enable_symlinks`, `--workspace_directory`, `--write_command_log`,
`startup:<os>` rc sections.

Unhonored startup flags:
- `--fatal_event_bus_exceptions`: Parsed only; Zel has no event bus.

`--delete_output_base_on_shutdown` only exists in Bazel HEAD; 9.3.2 rejects it as an unknown startup option, and so does Zel.

JVM-only startup flags (`--host_jvm_args`, `--host_jvm_debug`, `--host_jvm_profile`, `--extra_classpath`, `--server_javabase`,
`--experimental_use_compact_object_headers`) have no meaning for the native server and are accepted and ignored.

---

## 2. Execution & Action Strategy Options (`ExecutionOptions`, `LocalExecutionOptions`)

Honored (audited against `zel-server/src/exec_phase.rs`, `zel-exec`): `--subcommands`, `--jobs`, `--spawn_strategy`,
`--genrule_strategy`, `--strategy`, `--strategy_regexp`, `--verbose_failures`, `--local_resources`, `--local_test_jobs`,
`--local_termination_grace_seconds` / `--local_sigkill_grace_seconds`, `--allowed_local_actions_regex`, `--flaky_test_attempts`,
`--test_summary`, `--check_up_to_date`, `--experimental_local_lockfree_output` (dynamic default local list),
`--internal_spawn_scheduler` / `--experimental_spawn_scheduler`, `--dynamic_local_strategy`, `--dynamic_remote_strategy`,
`--dynamic_local_execution_delay`, `--experimental_dynamic_ignore_local_signals`,
`--experimental_dynamic_cancel_remote_branch_on_local_win`, `--debug_spawn_scheduler` (parsed only),
`--remote_local_fallback_strategy`.

Also honored: `--materialize_param_files`, `--test_keep_going`, `--test_strategy`, `--test_tmpdir`.

Also honored (`DynamicSpawnStrategy`, `zel-exec/src/dynamic_scheduler.rs`): `--experimental_dynamic_local_load_factor`
(local branches wait for a `ShrinkableSemaphore`-style permit: `--jobs` of them, or the available CPUs when the factor is
positive, shrunk by queue length when it is below 1), `--experimental_dynamic_slow_remote_time` (a local branch that waited
longer than this is scheduled before newer ones) and `--experimental_dynamic_exclude_tools` (spawns of targets built in the
exec configuration run remotely only). The remote branch of a cancelled race aborts its in-flight gRPC calls (RST_STREAM `CANCEL`), as `ClientCall.cancel` does; cancelled
calls are not retried and do not count toward the circuit breaker.

Unhonored flags: none known in this group.

---

## 3. Sandboxing & Worker Options (`SandboxOptions`, `WorkerOptions`)

Honored: `--sandbox_base`, `--sandbox_debug`, `--sandbox_default_allow_network`, `--sandbox_tmpfs_path`,
`--sandbox_writable_path`, `--sandbox_block_path`, `--sandbox_add_mount_pair`, `--sandbox_fake_hostname`,
`--sandbox_fake_username`, `--sandbox_explicit_pseudoterminal`, `--worker_max_instances`, `--worker_max_multiplex_instances`,
`--worker_multiplex`, `--worker_sandboxing`, `--worker_verbose`, `--worker_quit_after_build`, `--worker_extra_flag`,
`--experimental_worker_*` (cancellation, strict flagfiles, multiplex sandboxing),
`--experimental_use_windows_sandbox` / `--experimental_windows_sandbox_path` (external `windows-sandbox` binary; Windows-only,
`yes` fails when the binary is missing, `auto` falls back to `local`, `sandboxed` stays out of the default list).

`--experimental_use_hermetic_linux_sandbox` (hardlinked inputs, `-h` hermetic root) and `--reuse_sandbox_directories`
(on by default; per-mnemonic stash of finished symlink-tree sandboxes, refreshed with `cleanExisting`; not used with hermetic, debug or
Windows sandboxes) are honored by `zel-sandbox`.

Unhonored flags: none left in this group (`--experimental_inmemory_sandbox_stashes` is still not implemented).

---

## 4. Remote Execution & Caching Options (`RemoteOptions`, `AuthAndTLSOptions`)

Honored via `zel-remote` + `ExecRuntime` (`remote` strategy, remote cache wrapped around local strategies, `dynamic`):
`--remote_executor`, `--remote_cache`, `--remote_instance_name`, `--disk_cache`, `--remote_header`, `--remote_cache_header`,
`--remote_exec_header`, `--remote_download_outputs` (+ legacy shorthands), `--remote_upload_local_results`,
`--remote_accept_cached`, `--remote_timeout`, `--remote_retries`, `--remote_retry_max_delay`, `--remote_max_connections`,
`--remote_local_fallback`, `--remote_default_exec_properties`, `--credential_helper`, `--remote_proxy=unix:...`,
the server `--digest_function` (SHA256/MD5 only).

Unhonored (rejected with an explicit error or warning, see `crates/zel-remote/README.md`):
- TLS (`--tls_certificate`, `--tls_enabled`, `grpcs://`) is implemented in `zel-remote/src/transport.rs` and is no longer listed.
- `--google_credentials`: needs an OAuth token exchange over TLS (rejected when a remote cache is configured).
- `--remote_cache_compression`: warning, blobs are uncompressed.
- Lease extension (`--experimental_remote_cache_lease_extension`) extends the remote output metadata via periodic `FindMissingBlobs`, and the persisted action cache stores each remote output's expiry; entries are refreshed when their action is next checked, not at the moment of each extension, and `--rewind_lost_inputs` does not suppress it. (`--remote_grpc_log` is honored: REAPI and ByteStream calls on the cache and execution channels are logged as delimited `LogEntry` messages. The failure-rate circuit breaker, `--experimental_circuit_breaker_strategy=failure`, is honored for cache and execution calls; the execution call counts as one call including its retries.)
- Tests keep absolute paths: test spawns are never executed remotely (`no-remote-exec`) but use the caches.

---

## 5. Core Configuration & Toolchain Options (`CoreOptions`, `CppOptions`, `JavaOptions`, etc.)

Currently honored: `--compilation_mode` (`fastbuild`, `dbg`, `opt`), `--define` (`key=val`), `--config`, `--flag_alias`.

Honored since the integration pass: `--platforms`, `--extra_toolchains`, `--extra_execution_platforms`, `--deleted_packages`, `--repo_env`.

Also honored: `--action_env`, `--host_action_env`, `--cpu`, `--host_cpu`, `--features`, `--copt`, `--cxxopt`, `--conlyopt`,
`--linkopt`, `--strip`, `--javacopt`, `--jvmopt`, `--java_language_version`, `--stamp`.

Unhonored flags: none known in this group.

---

## 6. Starlark & Package Semantics Options (`BuildLanguageOptions`, `PackageOptions`)

Honored: `--incompatible_*` (via the semantics tables), `--default_visibility`, `--package_path`, `--max_computation_steps`.

Unhonored flags: none known in this group.

---

## 7. Testing Options (`TestOptions`, `TestSummaryOptions`)

Honored: `--test_filter`, `--test_arg`, `--test_env` (see environment notes), `--test_timeout`, `--cache_test_results`,
`--runs_per_test`, `--test_sharding_strategy`, `--test_tag_filters`, `--test_size_filters`, `--test_timeout_filters`,
`--test_lang_filters`, `--test_output`, `--build_tests_only`, coverage (`--instrumentation_filter`,
`--instrument_test_targets`, `--combined_report=lcov`).

Unhonored flags:
- `--coverage_support` / `--coverage_report_generator` label overrides (embedded Bazel scripts are used).

---

## 8. Build Event Protocol (BEP) & Logging (`BuildEventProtocolOptions`, `BuildEventServiceOptions`, `UiOptions`)

Currently honored: `--build_event_json_file`, `--profile`.

Also honored: `--build_event_binary_file`, `--build_event_text_file`, `--bes_backend`, `--bes_results_url`, `--color`, `--curses`,
`--terminal_columns`, `--show_progress`.

Unhonored flags: none known in this group.
