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

//! `--experimental_remote_downloader`: delegates downloads of external files to a Remote Asset
//! API `Fetch` service and reads the resulting blob from the remote cache. Mirrors
//! `GrpcRemoteDownloader`.

use crate::digest::DigestFn;
use crate::grpc::{Channel, GrpcStatus};
use crate::reapi_client::{ActionMeta, ReapiClient, RemoteError};
use std::collections::BTreeMap;
use std::sync::Arc;
use zel_proto::reapi::*;

const FETCH_BLOB: &str = "/build.bazel.remote.asset.v1.Fetch/FetchBlob";

/// Qualifier names understood by Bazel's remote downloader.
const QUALIFIER_CHECKSUM_SRI: &str = "checksum.sri";
const QUALIFIER_CANONICAL_ID: &str = "bazel.canonical_id";
const QUALIFIER_HTTP_HEADER_PREFIX: &str = "http_header:";
const QUALIFIER_HTTP_HEADER_URL_PREFIX: &str = "http_header_url:";

/// What one download asks the remote downloader for.
#[derive(Debug, Default, Clone)]
pub struct FetchParams {
    pub urls: Vec<String>,
    /// Request headers by name (several values are joined with a comma).
    pub headers: BTreeMap<String, Vec<String>>,
    /// Per-URL credential headers (`credentials.getRequestMetadata(url)`), parallel to `urls`;
    /// only sent with `--experimental_remote_downloader_propagate_credentials`.
    pub url_credentials: Vec<Vec<(String, String)>>,
    /// The expected checksum as a Subresource Integrity string.
    pub checksum_sri: Option<String>,
    pub canonical_id: String,
    /// Names the download in errors and request metadata.
    pub context: String,
}

pub struct RemoteDownloader {
    asset: Arc<Channel>,
    /// `--remote_downloader_header`, sent with every call (`newDownloaderHeadersInterceptor`).
    headers: Vec<(String, String)>,
    client: Arc<ReapiClient>,
    instance_name: String,
    digest_fn: DigestFn,
    propagate_credentials: bool,
}

impl std::fmt::Debug for RemoteDownloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteDownloader")
            .field("instance_name", &self.instance_name)
            .field("propagate_credentials", &self.propagate_credentials)
            .finish()
    }
}

impl RemoteDownloader {
    /// `asset` is the Remote Asset endpoint's channel; blobs are read through `client`'s cache.
    pub fn new(
        asset: Arc<Channel>,
        headers: Vec<(String, String)>,
        client: Arc<ReapiClient>,
        instance_name: String,
        digest_fn: DigestFn,
        propagate_credentials: bool,
    ) -> Self {
        Self {
            asset,
            headers,
            client,
            instance_name,
            digest_fn,
            propagate_credentials,
        }
    }

    /// `GrpcRemoteDownloader.newFetchBlobRequest`. `now_ms` is the current time in Unix epoch
    /// milliseconds.
    pub fn new_fetch_blob_request(&self, p: &FetchParams, now_ms: i64) -> FetchBlobRequest {
        new_fetch_blob_request(
            &self.instance_name,
            self.propagate_credentials,
            self.digest_fn.proto_value(),
            p,
            now_ms,
        )
    }

    /// Asks the Remote Asset service to fetch the file and returns its content from the cache.
    pub fn download(&self, p: &FetchParams) -> Result<Vec<u8>, RemoteError> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let request = self.new_fetch_blob_request(p, now_ms);
        let meta = ActionMeta {
            action_id: "remote_downloader".into(),
            target_id: p.context.clone(),
            ..Default::default()
        };
        let response: FetchBlobResponse =
            self.client
                .call_unary(&self.asset, FETCH_BLOB, &request, &meta, &self.headers)?;
        let status = response.status.clone().unwrap_or_default();
        if status.code != code::OK {
            return Err(RemoteError::Grpc(GrpcStatus::new(
                status.code,
                status.message,
            )));
        }
        let digest = response.blob_digest.ok_or_else(|| {
            RemoteError::Other("remote downloader response has no blob digest".into())
        })?;
        self.client.download_blob(&digest, &meta)
    }
}

/// See [`RemoteDownloader::new_fetch_blob_request`].
pub fn new_fetch_blob_request(
    instance_name: &str,
    propagate_credentials: bool,
    digest_function: i32,
    p: &FetchParams,
    now_ms: i64,
) -> FetchBlobRequest {
    let mut req = FetchBlobRequest {
        instance_name: instance_name.to_string(),
        digest_function,
        ..Default::default()
    };
    let q = |name: String, value: String| Qualifier { name, value };
    for (i, url) in p.urls.iter().enumerate() {
        req.uris.push(url.clone());
        if !propagate_credentials {
            continue;
        }
        for (k, v) in p.url_credentials.get(i).into_iter().flatten() {
            req.qualifiers.push(q(
                format!("{QUALIFIER_HTTP_HEADER_URL_PREFIX}{i}:{k}"),
                v.clone(),
            ));
        }
    }
    match &p.checksum_sri {
        Some(sri) => req
            .qualifiers
            .push(q(QUALIFIER_CHECKSUM_SRI.into(), sri.clone())),
        None => {
            // Without a checksum, never accept cached content. The timestamp is offset by an
            // hour to account for clock skew.
            let ms = now_ms + 3_600_000;
            req.oldest_content_accepted = Some(Timestamp {
                seconds: ms.div_euclid(1000),
                nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
            });
        }
    }
    if !p.canonical_id.is_empty() {
        req.qualifiers
            .push(q(QUALIFIER_CANONICAL_ID.into(), p.canonical_id.clone()));
    }
    for (k, v) in &p.headers {
        // RFC 9110 permits merging the field values with a comma.
        req.qualifiers
            .push(q(format!("{QUALIFIER_HTTP_HEADER_PREFIX}{k}"), v.join(",")));
    }
    req
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_server::FakeReapiServer;
    use crate::reapi_client::ReapiConfig;

    fn downloader(server: &FakeReapiServer, propagate: bool) -> RemoteDownloader {
        let channel = || Arc::new(Channel::new(server.connector(), 4, vec![]));
        let client = ReapiClient::new(channel(), None, ReapiConfig::default());
        RemoteDownloader::new(
            channel(),
            vec![("x-dl".to_string(), "1".to_string())],
            Arc::new(client),
            "inst".into(),
            DigestFn::Sha256,
            propagate,
        )
    }

    fn params(url: &str) -> FetchParams {
        FetchParams {
            urls: vec![url.into()],
            headers: BTreeMap::from([("Accept".to_string(), vec!["a".into(), "b".into()])]),
            url_credentials: vec![vec![("Authorization".into(), "Bearer t".into())]],
            checksum_sri: Some("sha256-abc".into()),
            canonical_id: "canon".into(),
            context: "ctx".into(),
        }
    }

    fn qualifiers(r: &FetchBlobRequest) -> Vec<(String, String)> {
        r.qualifiers
            .iter()
            .map(|q| (q.name.clone(), q.value.clone()))
            .collect()
    }

    #[test]
    fn request_carries_checksum_canonical_id_and_headers() {
        let r = new_fetch_blob_request("inst", false, 1, &params("https://x/y"), 0);
        assert_eq!(r.instance_name, "inst");
        assert_eq!(r.uris, vec!["https://x/y"]);
        assert_eq!(
            qualifiers(&r),
            vec![
                ("checksum.sri".to_string(), "sha256-abc".to_string()),
                ("bazel.canonical_id".to_string(), "canon".to_string()),
                ("http_header:Accept".to_string(), "a,b".to_string()),
            ]
        );
        assert!(r.oldest_content_accepted.is_none());
    }

    #[test]
    fn request_without_checksum_refuses_cached_content_and_can_propagate_credentials() {
        let mut p = params("https://x/y");
        p.checksum_sri = None;
        let r = new_fetch_blob_request("", true, 1, &p, 1_700_000_000_500);
        let t = r.oldest_content_accepted.clone().unwrap();
        assert_eq!((t.seconds, t.nanos), (1_700_003_600, 500_000_000));
        assert_eq!(
            qualifiers(&r)[0],
            (
                "http_header_url:0:Authorization".to_string(),
                "Bearer t".to_string()
            )
        );
    }

    #[test]
    fn downloads_the_fetched_blob_from_the_cache() {
        let server = FakeReapiServer::new();
        server.put_asset("https://example.com/f.txt", b"payload");
        let got = downloader(&server, false)
            .download(&params("https://example.com/f.txt"))
            .unwrap();
        assert_eq!(got, b"payload");
        let seen = server.fetch_blob_requests();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].uris, vec!["https://example.com/f.txt"]);
        let headers = server.last_headers("FetchBlob").unwrap();
        assert!(
            headers.iter().any(|(k, v)| k == "x-dl" && v == "1"),
            "{headers:?}"
        );
    }

    #[test]
    fn fetch_blob_request_uses_the_remote_asset_field_numbers() {
        let r = FetchBlobRequest {
            instance_name: "i".into(),
            uris: vec!["u".into()],
            digest_function: 1,
            ..Default::default()
        };
        // instance_name = 1, uris = 4, digest_function = 6.
        assert_eq!(r.encode_to_vec(), [0x0a, 1, b'i', 0x22, 1, b'u', 0x30, 1]);
    }

    #[test]
    fn a_failed_fetch_status_is_an_error() {
        let server = FakeReapiServer::new();
        let err = downloader(&server, false)
            .download(&params("https://example.com/missing"))
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }
}
