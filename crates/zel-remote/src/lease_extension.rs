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

//! `--experimental_remote_cache_lease_extension`: periodically sends `FindMissingBlobs` for the
//! outputs known only by digest, which makes the cache extend their lease, and pushes back the
//! expiry of the ones that are still alive. Mirrors `RemoteLeaseExtension` and `LeaseService`.

use crate::action_filesystem::RemoteOutputs;
use crate::reapi_client::{ActionMeta, ReapiClient};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Stop {
    stopped: Mutex<bool>,
    cv: Condvar,
}

/// Background lease extension; started once (`LeaseService.finalizeAction`) and stopped when the
/// command ends (`finalizeExecution`) or the owner is dropped.
#[derive(Default)]
pub(crate) struct LeaseExtension {
    started: AtomicBool,
    stop: Arc<Stop>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl LeaseExtension {
    /// Starts the extension thread on the first call; later calls are no-ops. The first round runs
    /// immediately, then again when the earliest output is about to expire.
    pub(crate) fn start(&self, outputs: RemoteOutputs, client: Arc<ReapiClient>, ttl: Duration) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let stop = self.stop.clone();
        let spawned = std::thread::Builder::new()
            .name("lease-extension".into())
            .spawn(move || run(&outputs, &client, ttl, &stop));
        if let Ok(h) = spawned {
            *self.handle.lock().unwrap() = Some(h);
        }
    }

    pub(crate) fn stop(&self) {
        *self.stop.stopped.lock().unwrap() = true;
        self.stop.cv.notify_all();
        if let Some(h) = self.handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for LeaseExtension {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(outputs: &RemoteOutputs, client: &ReapiClient, ttl: Duration, stop: &Stop) {
    loop {
        if *stop.stopped.lock().unwrap() {
            return;
        }
        let earliest_expiration = extend_leases(outputs, client, ttl);
        // Only extend again when one of the outputs is about to expire.
        let delay = earliest_expiration.saturating_duration_since(Instant::now());
        let guard = stop.stopped.lock().unwrap();
        let (guard, _) = stop
            .cv
            .wait_timeout_while(guard, delay, |stopped| !*stopped)
            .unwrap();
        if *guard {
            return;
        }
    }
}

/// One round (`RemoteLeaseExtension.doExtendLeases`); returns the earliest time an output could
/// expire now.
fn extend_leases(outputs: &RemoteOutputs, client: &ReapiClient, ttl: Duration) -> Instant {
    // Every known output gets extended, so the earliest possible expiry is now + ttl.
    let earliest_expiration = Instant::now() + ttl;
    let snapshot: Vec<(String, zel_proto::reapi::Digest)> = outputs
        .lock()
        .unwrap()
        .iter()
        .map(|(path, o)| (path.clone(), o.digest.clone()))
        .collect();
    if snapshot.is_empty() {
        return earliest_expiration;
    }
    let digests: Vec<_> = snapshot.iter().map(|(_, d)| d.clone()).collect();
    let meta = ActionMeta {
        action_id: "lease-extension".into(),
        ..Default::default()
    };
    // A failed call is not fatal: the next round tries again.
    let Ok(missing) = client.find_missing_blobs(&digests, &meta) else {
        return earliest_expiration;
    };
    let missing: HashSet<String> = missing.into_iter().map(|d| d.hash).collect();
    let mut outputs = outputs.lock().unwrap();
    for (path, digest) in snapshot {
        // Only extend outputs that are still alive remotely and were not replaced meanwhile.
        if missing.contains(&digest.hash) {
            continue;
        }
        if let Some(o) = outputs.get_mut(&path) {
            if o.digest.hash == digest.hash {
                o.expires_at = earliest_expiration;
            }
        }
    }
    earliest_expiration
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_filesystem::RemoteOutput;
    use crate::fake_server::FakeReapiServer;
    use crate::grpc::Channel;
    use crate::reapi_client::{ReapiClient, ReapiConfig};
    use std::collections::HashMap;

    #[test]
    fn extends_only_outputs_that_are_still_alive_remotely() {
        let s = FakeReapiServer::new();
        let alive = s.put_blob(b"alive");
        let evicted = s.put_blob(b"evicted");
        s.remove_blob(&evicted);
        let client = ReapiClient::new(
            Arc::new(Channel::new(s.connector(), 4, vec![])),
            None,
            ReapiConfig::default(),
        );
        let soon = Instant::now() + Duration::from_secs(1);
        let entry = |digest| RemoteOutput {
            digest,
            executable: false,
            expires_at: soon,
        };
        let outputs: RemoteOutputs = Arc::new(Mutex::new(HashMap::from([
            ("out/alive".to_string(), entry(alive)),
            ("out/evicted".to_string(), entry(evicted)),
        ])));
        let earliest = extend_leases(&outputs, &client, Duration::from_secs(3600));
        let map = outputs.lock().unwrap();
        assert_eq!(map["out/alive"].expires_at, earliest);
        assert!(earliest > soon + Duration::from_secs(3000));
        // Evicted blobs keep their old expiry, so they are not trusted once it passes.
        assert_eq!(map["out/evicted"].expires_at, soon);
    }

    #[test]
    fn stop_ends_the_background_thread() {
        let s = FakeReapiServer::new();
        let client = Arc::new(ReapiClient::new(
            Arc::new(Channel::new(s.connector(), 4, vec![])),
            None,
            ReapiConfig::default(),
        ));
        let lease = LeaseExtension::default();
        let outputs: RemoteOutputs = Arc::default();
        lease.start(outputs.clone(), client.clone(), Duration::from_secs(3600));
        // A second start is a no-op.
        lease.start(outputs, client, Duration::from_secs(3600));
        lease.stop();
        assert!(lease.handle.lock().unwrap().is_none());
    }
}
