//! Connects `--experimental_repo_remote_exec` to the REAPI client: `rctx.execute` (zel-bzlmod)
//! only sees the [`RepoRemoteExecutor`] trait.

use crate::exec_phase::ParsedSource;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use zel_bzlmod::repo_remote_exec::{RemoteExecOutput, RepoRemoteExecutor};
use zel_options::parser::ParsedCommandOptions;
use zel_remote::options::RemoteOptions;
use zel_remote::repo_remote_exec::RepoRemoteExecutor as Client;

/// Registers the factory with `rctx.execute` (idempotent).
pub(crate) fn install() {
    zel_bzlmod::repo_remote_exec::set_factory(factory);
}

fn factory(parsed: &ParsedCommandOptions) -> Result<Option<Arc<dyn RepoRemoteExecutor>>, String> {
    let options = RemoteOptions::from_source(&ParsedSource {
        parsed,
        digest_function: Some(
            zel_exec::digest::server_digest_function()
                .name()
                .replace('-', ""),
        ),
    })?;
    // Without a remote executor, remotable rules run locally.
    if options.remote_executor.is_none() {
        return Ok(None);
    }
    Ok(Some(Arc::new(LazyExecutor {
        options,
        client: OnceLock::new(),
    })))
}

/// Connects on first use, so commands that never execute remotely do not pay for it.
struct LazyExecutor {
    options: RemoteOptions,
    client: OnceLock<Result<Client, String>>,
}

impl std::fmt::Debug for LazyExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazyExecutor")
    }
}

impl RepoRemoteExecutor for LazyExecutor {
    fn execute(
        &self,
        arguments: &[String],
        input_files: &BTreeMap<String, PathBuf>,
        execution_properties: &BTreeMap<String, String>,
        environment: &BTreeMap<String, String>,
        working_directory: &str,
        timeout: Duration,
    ) -> Result<RemoteExecOutput, String> {
        let client = self
            .client
            .get_or_init(|| {
                let client = self
                    .options
                    .build_client("repo-remote-exec")?
                    .ok_or_else(|| "--remote_executor requires a gRPC endpoint".to_string())?;
                Ok(Client::new(
                    Arc::new(client),
                    self.options.digest_fn,
                    self.options.accept_cached,
                ))
            })
            .as_ref()
            .map_err(Clone::clone)?;
        let r = client.execute(
            arguments,
            input_files,
            execution_properties,
            environment,
            working_directory,
            timeout,
        )?;
        Ok(RemoteExecOutput {
            exit_code: r.exit_code,
            stdout: r.stdout,
            stderr: r.stderr,
        })
    }
}
