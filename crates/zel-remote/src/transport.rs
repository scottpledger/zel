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

//! Byte transports for HTTP/2 and HTTP/1.1: plaintext TCP, native in-process TLS / mTLS via
//! `rustls` (`grpcs://`, `https://`, `--tls_certificate`, `--tls_client_certificate`,
//! `--tls_client_key`, `--tls_authority_override`), Unix domain sockets (`unix:...`), and an
//! in-memory duplex pipe (used by in-process fake servers).

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};

/// A connected byte stream split into halves plus a shutdown hook.
pub struct Transport {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub shutdown: Box<dyn Fn() + Send + Sync>,
}

/// Something that can open new transports to a fixed endpoint.
pub trait Connector: Send + Sync {
    fn connect(&self) -> io::Result<Transport>;
    /// Opens a transport applying `timeout` as the connect and socket read/write idle timeout
    /// when non-zero. Connectors without kernel socket timeouts fall back to [`Self::connect`]
    /// and rely on caller-level idle watchdogs.
    fn connect_with_timeout(&self, _timeout: Duration) -> io::Result<Transport> {
        self.connect()
    }
    /// Opens a transport applying `timeout` only to connection establishment (TCP connect / TLS
    /// handshake), without setting socket read/write idle timeouts. Persistent pooled HTTP/2
    /// channels use this so idle connections are not torn down by a single RPC's short timeout.
    fn connect_with_dial_timeout(&self, _timeout: Duration) -> io::Result<Transport> {
        self.connect()
    }
    /// Value used for the HTTP/2 `:authority` pseudo-header (or HTTP/1.1 `Host`).
    fn authority(&self) -> String;
}

/// Shared pure-Rust `rustls` crypto provider.
pub fn tls_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls_rustcrypto::provider()))
        .clone()
}

fn effective_dial_timeout(configured: Duration, caller: Duration) -> Duration {
    match (configured.is_zero(), caller.is_zero()) {
        (true, _) => caller,
        (_, true) => configured,
        (false, false) => configured.min(caller),
    }
}

/// Plaintext TCP.
pub struct TcpConnector {
    pub host: String,
    pub port: u16,
    pub connect_timeout: Duration,
    pub authority_override: Option<String>,
    pub tcp_keepalive: Option<TcpKeepalive>,
}

fn connect_addrs_with<I, F>(
    addrs: I,
    connect_timeout: Duration,
    io_timeout: Option<Duration>,
    keepalive: Option<&TcpKeepalive>,
    mut dial: F,
) -> io::Result<Transport>
where
    I: IntoIterator<Item = SocketAddr>,
    F: FnMut(&SocketAddr, Option<Duration>) -> io::Result<TcpStream>,
{
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no addresses resolved");
    let dial_timeout = (!connect_timeout.is_zero()).then_some(connect_timeout);
    let active_io_timeout = io_timeout.filter(|t| !t.is_zero());
    for addr in addrs {
        match dial(&addr, dial_timeout) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                if let Some(ka) = keepalive {
                    apply_tcp_keepalive(&s, ka);
                }
                if let Some(t) = active_io_timeout {
                    let _ = s.set_read_timeout(Some(t));
                    let _ = s.set_write_timeout(Some(t));
                }
                let r = s.try_clone()?;
                let w = s.try_clone()?;
                if let Some(t) = active_io_timeout {
                    let _ = r.set_read_timeout(Some(t));
                    let _ = w.set_write_timeout(Some(t));
                }
                return Ok(Transport {
                    reader: Box::new(r),
                    writer: Box::new(w),
                    shutdown: Box::new(move || {
                        let _ = s.shutdown(Shutdown::Both);
                    }),
                });
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn connect_addrs<I>(
    addrs: I,
    connect_timeout: Duration,
    io_timeout: Option<Duration>,
    keepalive: Option<&TcpKeepalive>,
) -> io::Result<Transport>
where
    I: IntoIterator<Item = SocketAddr>,
{
    connect_addrs_with(
        addrs,
        connect_timeout,
        io_timeout,
        keepalive,
        |addr, timeout| match timeout {
            Some(dur) => TcpStream::connect_timeout(addr, dur),
            None => TcpStream::connect(*addr),
        },
    )
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

impl TcpConnector {
    pub fn new(host: String, port: u16, connect_timeout: Duration) -> Self {
        Self {
            host,
            port,
            connect_timeout,
            authority_override: None,
            tcp_keepalive: None,
        }
    }

    fn connect_internal(
        &self,
        connect_timeout: Duration,
        io_timeout: Option<Duration>,
    ) -> io::Result<Transport> {
        let lookup_host = strip_ipv6_brackets(&self.host);
        let addrs = (lookup_host, self.port).to_socket_addrs()?;
        connect_addrs(
            addrs,
            connect_timeout,
            io_timeout,
            self.tcp_keepalive.as_ref(),
        )
    }
}

impl Connector for TcpConnector {
    fn connect(&self) -> io::Result<Transport> {
        self.connect_internal(self.connect_timeout, None)
    }

    fn connect_with_timeout(&self, timeout: Duration) -> io::Result<Transport> {
        self.connect_internal(timeout, Some(timeout))
    }

    fn connect_with_dial_timeout(&self, timeout: Duration) -> io::Result<Transport> {
        let effective = effective_dial_timeout(self.connect_timeout, timeout);
        self.connect_internal(effective, None)
    }

    fn authority(&self) -> String {
        if let Some(ov) = &self.authority_override {
            if !ov.is_empty() {
                return ov.clone();
            }
        }
        let bare = strip_ipv6_brackets(&self.host);
        if bare.contains(':') {
            format!("[{bare}]:{}", self.port)
        } else {
            format!("{bare}:{}", self.port)
        }
    }
}

/// TLS / mTLS client configuration mirroring Bazel's `AuthAndTLSOptions` + `GoogleAuthUtils`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsConfig {
    pub ca_certificate: Option<PathBuf>,
    pub client_certificate: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub authority_override: Option<String>,
    /// `--grpc_tcp_keepalive*`: kernel TCP keep-alive on dialed sockets (`None` leaves the OS
    /// defaults untouched).
    pub tcp_keepalive: Option<TcpKeepalive>,
}

/// TCP keep-alive probe schedule (`SO_KEEPALIVE` + `TCP_KEEPIDLE`/`INTVL`/`CNT`), mirroring
/// Bazel's `--grpc_tcp_keepalive_time`, `--grpc_tcp_keepalive_interval` and
/// `--grpc_tcp_keepalive_count`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpKeepalive {
    pub time: Duration,
    pub interval: Duration,
    pub count: u32,
}

impl Default for TcpKeepalive {
    fn default() -> Self {
        Self {
            time: Duration::from_secs(60),
            interval: Duration::from_secs(10),
            count: 3,
        }
    }
}

/// Enables TCP keep-alive on `s`. Best effort: failures to set individual options are ignored,
/// as on platforms without the tuning knobs.
#[cfg(unix)]
pub fn apply_tcp_keepalive(s: &TcpStream, ka: &TcpKeepalive) {
    use std::os::fd::AsRawFd;
    fn set(fd: i32, level: i32, name: i32, val: i32) -> bool {
        // SAFETY: `val` outlives the call and the length matches its type.
        unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                &val as *const i32 as *const libc::c_void,
                std::mem::size_of::<i32>() as libc::socklen_t,
            ) == 0
        }
    }
    let fd = s.as_raw_fd();
    let secs = |d: Duration| d.as_secs().clamp(1, i32::MAX as u64) as i32;
    if !set(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1) {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    set(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, secs(ka.time));
    #[cfg(target_vendor = "apple")]
    set(fd, libc::IPPROTO_TCP, libc::TCP_KEEPALIVE, secs(ka.time));
    #[cfg(not(any(target_os = "openbsd", target_os = "solaris", target_os = "illumos")))]
    {
        set(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPINTVL,
            secs(ka.interval),
        );
        set(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPCNT,
            ka.count.clamp(1, i32::MAX as u32) as i32,
        );
    }
}

#[cfg(not(unix))]
pub fn apply_tcp_keepalive(_s: &TcpStream, _ka: &TcpKeepalive) {}

impl TlsConfig {
    /// Validates TLS certificate and client key paths before connecting.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ca) = &self.ca_certificate {
            if !ca.is_file() {
                return Err(format!(
                    "TLS certificate file does not exist: {}",
                    ca.display()
                ));
            }
        }
        match (&self.client_certificate, &self.client_key) {
            (Some(cert), Some(key)) => {
                if !cert.is_file() {
                    return Err(format!(
                        "TLS client certificate file does not exist: {}",
                        cert.display()
                    ));
                }
                if !key.is_file() {
                    return Err(format!(
                        "TLS client key file does not exist: {}",
                        key.display()
                    ));
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "Both --tls_client_certificate and --tls_client_key must be specified together"
                        .to_string(),
                );
            }
            (None, None) => {}
        }
        Ok(())
    }
}

/// Native in-process TLS / mTLS transport backed by `rustls` with strict certificate verification,
/// SNI, hostname/IP SAN verification, optional custom CA bundle isolation, system root certificates
/// with `webpki-roots` fallback, mTLS client cert/key, ALPN (`h2` for gRPC, HTTP/1.1 when unset),
/// and optional Unix domain socket proxy tunneling.
pub struct TlsConnector {
    pub host: String,
    pub port: u16,
    pub connect_timeout: Duration,
    pub alpn: Option<String>,
    pub tls: TlsConfig,
    /// Optional Unix socket proxy (`--remote_proxy=unix:...`) when tunneling TLS over a proxy.
    pub unix_proxy: Option<String>,
}

enum RawStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl RawStream {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            RawStream::Tcp(s) => Ok(RawStream::Tcp(s.try_clone()?)),
            #[cfg(unix)]
            RawStream::Unix(s) => Ok(RawStream::Unix(s.try_clone()?)),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            RawStream::Tcp(s) => s.set_read_timeout(dur),
            #[cfg(unix)]
            RawStream::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            RawStream::Tcp(s) => s.set_write_timeout(dur),
            #[cfg(unix)]
            RawStream::Unix(s) => s.set_write_timeout(dur),
        }
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            RawStream::Tcp(s) => s.shutdown(how),
            #[cfg(unix)]
            RawStream::Unix(s) => s.shutdown(how),
        }
    }
}

impl Read for RawStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            RawStream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            RawStream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for RawStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            RawStream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            RawStream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            RawStream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            RawStream::Unix(s) => s.flush(),
        }
    }
}

fn strip_port_from_authority(auth: &str) -> &str {
    if let Some(rest) = auth.strip_prefix('[') {
        if let Some((ipv6, _)) = rest.split_once(']') {
            return ipv6;
        }
    }
    match auth.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => auth,
    }
}

fn resolve_verify_peer<'a>(host: &'a str, authority_override: Option<&'a str>) -> &'a str {
    authority_override
        .filter(|s| !s.is_empty())
        .map(strip_port_from_authority)
        .map(strip_ipv6_brackets)
        .unwrap_or_else(|| strip_ipv6_brackets(host))
}

fn read_pem_certs(path: &Path, label: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let bytes = std::fs::read(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("failed to read {label} '{}': {e}", path.display()),
        )
    })?;
    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(&bytes) {
        let cert = item.map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid PEM in {label} '{}': {e}", path.display()),
            )
        })?;
        certs.push(cert);
    }
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no certificates found in {label} '{}'", path.display()),
        ));
    }
    Ok(certs)
}

fn read_pem_private_key(path: &Path) -> io::Result<PrivateKeyDer<'static>> {
    let bytes = std::fs::read(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("failed to read TLS client key '{}': {e}", path.display()),
        )
    })?;
    PrivateKeyDer::from_pem_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PEM in TLS client key '{}': {e}", path.display()),
        )
    })
}

fn build_root_cert_store(ca_certificate: Option<&Path>) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    if let Some(ca_path) = ca_certificate {
        // Isolate trust store strictly to the configured `--tls_certificate` bundle.
        let certs = read_pem_certs(ca_path, "TLS CA certificate")?;
        let mut added = 0usize;
        let mut last_err = None;
        for cert in certs {
            match roots.add(cert) {
                Ok(()) => added += 1,
                Err(e) => last_err = Some(e),
            }
        }
        if added == 0 {
            let detail = last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no valid root certificates".to_string());
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "failed to load TLS CA certificate '{}': {detail}",
                    ca_path.display()
                ),
            ));
        }
        return Ok(roots);
    }

    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(roots)
}

fn build_client_config(tls: &TlsConfig, alpn: Option<&str>) -> io::Result<Arc<ClientConfig>> {
    let roots = build_root_cert_store(tls.ca_certificate.as_deref())?;
    let builder = ClientConfig::builder_with_provider(tls_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("TLS config error: {e}")))?
        .with_root_certificates(roots);

    let mut cfg = match (&tls.client_certificate, &tls.client_key) {
        (Some(cert_path), Some(key_path)) => {
            let chain = read_pem_certs(cert_path, "TLS client certificate")?;
            let key = read_pem_private_key(key_path)?;
            builder.with_client_auth_cert(chain, key).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("TLS client certificate/key error: {e}"),
                )
            })?
        }
        _ => builder.with_no_client_auth(),
    };

    if let Some(alpn_str) = alpn {
        cfg.alpn_protocols = alpn_str
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.as_bytes().to_vec())
            .collect();
    }

    Ok(Arc::new(cfg))
}

fn tls_error_to_io(err: rustls::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("TLS verification/handshake error: {err}"),
    )
}

fn drain_tls_writes(conn: &mut ClientConnection, out: &mut Vec<u8>) -> io::Result<()> {
    while conn.wants_write() {
        conn.write_tls(out)?;
    }
    Ok(())
}

/// Full-duplex TLS reader sharing `ClientConnection` without ever holding locks during blocking
/// socket I/O. Lock hierarchy invariant: ALWAYS acquire `write_sock` before `conn`, NEVER hold
/// either lock across blocking socket reads or writes.
struct TlsReader {
    read_sock: RawStream,
    conn: Arc<Mutex<ClientConnection>>,
    write_sock: Arc<Mutex<RawStream>>,
    pending_tls_write: Arc<AtomicBool>,
    raw_buf: Vec<u8>,
    raw_pos: usize,
    raw_len: usize,
}

/// Drains any buffered TLS ciphertext queued in `conn` (including control records generated by
/// `TlsReader` such as TLS 1.3 `KeyUpdate` responses) onto `ws`, then releases `ws` using a
/// lock-free handoff check so a concurrent `TlsReader::try_flush_pending` whose `try_lock()`
/// raced with `drop(ws)` can never leave records unsent.
fn flush_pending_tls_and_release<'a>(
    conn: &Mutex<ClientConnection>,
    write_sock: &'a Mutex<RawStream>,
    mut ws: std::sync::MutexGuard<'a, RawStream>,
    pending_tls_write: &AtomicBool,
    flush_sock: bool,
) -> io::Result<()> {
    loop {
        while pending_tls_write.swap(false, Ordering::SeqCst) {
            let mut extra = Vec::new();
            {
                let mut c = conn.lock().unwrap();
                drain_tls_writes(&mut c, &mut extra)?;
            }
            if !extra.is_empty() {
                ws.write_all(&extra)?;
            }
        }
        if flush_sock {
            ws.flush()?;
        }
        drop(ws);
        if !pending_tls_write.load(Ordering::SeqCst) {
            return Ok(());
        }
        // A concurrent `TlsReader` set `pending_tls_write` before `drop(ws)` and may have failed
        // `try_lock()`. Re-acquire non-blockingly; if another thread already holds `write_sock`,
        // it will run this same drain-and-recheck protocol before releasing.
        match write_sock.try_lock() {
            Ok(next_ws) => ws = next_ws,
            Err(_) => return Ok(()),
        }
    }
}

impl TlsReader {
    fn try_flush_pending(&self) {
        self.pending_tls_write.store(true, Ordering::SeqCst);
        if let Ok(ws) = self.write_sock.try_lock() {
            let _ = flush_pending_tls_and_release(
                &self.conn,
                &self.write_sock,
                ws,
                &self.pending_tls_write,
                false,
            );
        }
    }
}

impl Read for TlsReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let (read_res, wants_write) = {
                let mut c = self.conn.lock().unwrap();
                let r = c.reader().read(out);
                let ww = c.wants_write();
                (r, ww)
            };
            if wants_write {
                self.try_flush_pending();
            }
            match read_res {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }

            if self.raw_pos < self.raw_len {
                let (proc_res, wants_write, made_progress) = {
                    let mut c = self.conn.lock().unwrap();
                    let mut slice = &self.raw_buf[self.raw_pos..self.raw_len];
                    let fed = c.read_tls(&mut slice)?;
                    self.raw_pos += fed;
                    let pr = c.process_new_packets();
                    let ww = c.wants_write();
                    let progressed =
                        fed > 0 || pr.as_ref().is_ok_and(|s| s.plaintext_bytes_to_read() > 0);
                    (pr, ww, progressed)
                };
                if wants_write {
                    self.try_flush_pending();
                }
                proc_res.map_err(tls_error_to_io)?;
                if !made_progress {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "TLS deframer made no progress",
                    ));
                }
                continue;
            }

            let n = match self.read_sock.read(&mut self.raw_buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                let mut c = self.conn.lock().unwrap();
                match c.reader().read(out) {
                    Ok(k) => return Ok(k),
                    // Many HTTP/1.1 servers and proxies close TCP on `Connection: close` without
                    // sending a TLS `close_notify` alert; treat EOF after all decrypted bytes are
                    // drained as clean EOF (`Ok(0)`) so `read_to_end` preserves complete bodies
                    // (framing/digest validation catches genuine truncations at upper layers).
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                    Err(e) => return Err(e),
                }
            }
            self.raw_pos = 0;
            self.raw_len = n;
        }
    }
}

/// Full-duplex TLS writer. Encrypts plaintext into a temporary buffer under `conn`, releases
/// `conn`, and writes ciphertext to `write_sock` so concurrent `TlsReader` never blocks on socket
/// writes.
struct TlsWriter {
    conn: Arc<Mutex<ClientConnection>>,
    write_sock: Arc<Mutex<RawStream>>,
    pending_tls_write: Arc<AtomicBool>,
}

impl Write for TlsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut ws = self.write_sock.lock().unwrap();
        let mut encrypted = Vec::new();
        let n = {
            let mut c = self.conn.lock().unwrap();
            self.pending_tls_write.store(false, Ordering::SeqCst);
            drain_tls_writes(&mut c, &mut encrypted)?;
            let n = c.writer().write(buf)?;
            drain_tls_writes(&mut c, &mut encrypted)?;
            n
        };
        if !encrypted.is_empty() {
            ws.write_all(&encrypted)?;
        }
        flush_pending_tls_and_release(
            &self.conn,
            &self.write_sock,
            ws,
            &self.pending_tls_write,
            false,
        )?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut ws = self.write_sock.lock().unwrap();
        let mut encrypted = Vec::new();
        {
            let mut c = self.conn.lock().unwrap();
            self.pending_tls_write.store(false, Ordering::SeqCst);
            c.writer().flush()?;
            drain_tls_writes(&mut c, &mut encrypted)?;
        }
        if !encrypted.is_empty() {
            ws.write_all(&encrypted)?;
        }
        flush_pending_tls_and_release(
            &self.conn,
            &self.write_sock,
            ws,
            &self.pending_tls_write,
            true,
        )
    }
}

impl TlsConnector {
    fn open_raw_stream(&self, dial_timeout: Duration) -> io::Result<RawStream> {
        if let Some(unix_path) = &self.unix_proxy {
            #[cfg(unix)]
            {
                let s = std::os::unix::net::UnixStream::connect(unix_path)?;
                return Ok(RawStream::Unix(s));
            }
            #[cfg(not(unix))]
            {
                let _ = unix_path;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "TLS over Unix socket proxy is only supported on Unix platforms",
                ));
            }
        }

        let lookup_host = strip_ipv6_brackets(&self.host);
        let addrs: Vec<SocketAddr> = (lookup_host, self.port).to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no addresses resolved",
            ));
        }

        let per_addr_timeout = (!dial_timeout.is_zero()).then_some(dial_timeout);
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no addresses resolved");
        for addr in addrs {
            let attempt = match per_addr_timeout {
                Some(dur) => TcpStream::connect_timeout(&addr, dur),
                None => TcpStream::connect(addr),
            };
            match attempt {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    if let Some(ka) = &self.tls.tcp_keepalive {
                        apply_tcp_keepalive(&s, ka);
                    }
                    return Ok(RawStream::Tcp(s));
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn connect_internal(
        &self,
        dial_timeout: Duration,
        io_timeout: Option<Duration>,
    ) -> io::Result<Transport> {
        self.tls
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let client_config = build_client_config(&self.tls, self.alpn.as_deref())?;
        let verify_peer = resolve_verify_peer(&self.host, self.tls.authority_override.as_deref());
        let server_name = ServerName::try_from(verify_peer.to_string()).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid TLS server name '{verify_peer}': {e}"),
            )
        })?;

        let mut stream = self.open_raw_stream(dial_timeout)?;
        // Start the TLS handshake deadline after `open_raw_stream` succeeds so that a blackholed
        // earlier address in dual-stack fallback does not exhaust the handshake budget for a
        // subsequent connected address.
        let deadline = (!dial_timeout.is_zero()).then(|| Instant::now() + dial_timeout);
        let mut conn =
            ClientConnection::new(client_config, server_name).map_err(tls_error_to_io)?;

        while conn.is_handshaking() {
            if let Some(dl) = deadline {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("TLS connection/handshake timed out after {dial_timeout:?}"),
                    ));
                }
                let _ = stream.set_read_timeout(Some(remaining));
                let _ = stream.set_write_timeout(Some(remaining));
            }
            match conn.complete_io(&mut stream) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("TLS connection/handshake timed out after {dial_timeout:?}"),
                    ));
                }
                Err(e) => return Err(e),
            }
        }

        // Flush any remaining post-handshake TLS flight (e.g., TLS 1.3 client Finished).
        while conn.wants_write() {
            if let Some(dl) = deadline {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("TLS connection/handshake timed out after {dial_timeout:?}"),
                    ));
                }
                let _ = stream.set_write_timeout(Some(remaining));
            }
            conn.write_tls(&mut stream)?;
        }

        // Clear handshake timeouts or apply caller-requested post-handshake socket timeouts.
        let active_io_timeout = io_timeout.filter(|t| !t.is_zero());
        let _ = stream.set_read_timeout(active_io_timeout);
        let _ = stream.set_write_timeout(active_io_timeout);

        let read_sock = stream.try_clone()?;
        let write_sock = stream.try_clone()?;
        let _ = read_sock.set_read_timeout(active_io_timeout);
        let _ = write_sock.set_write_timeout(active_io_timeout);

        let conn = Arc::new(Mutex::new(conn));
        let write_sock = Arc::new(Mutex::new(write_sock));
        let pending_tls_write = Arc::new(AtomicBool::new(false));

        let shutdown_conn = conn.clone();
        let shutdown_write_sock = write_sock.clone();
        Ok(Transport {
            reader: Box::new(TlsReader {
                read_sock,
                conn: conn.clone(),
                write_sock: write_sock.clone(),
                pending_tls_write: pending_tls_write.clone(),
                raw_buf: vec![0u8; 16 * 1024],
                raw_pos: 0,
                raw_len: 0,
            }),
            writer: Box::new(TlsWriter {
                conn,
                write_sock,
                pending_tls_write,
            }),
            shutdown: Box::new(move || {
                if let Ok(mut ws) = shutdown_write_sock.try_lock() {
                    let mut bye = Vec::new();
                    if let Ok(mut c) = shutdown_conn.lock() {
                        c.send_close_notify();
                        let _ = drain_tls_writes(&mut c, &mut bye);
                    }
                    if !bye.is_empty() {
                        let _ = ws.write_all(&bye);
                    }
                }
                let _ = stream.shutdown(Shutdown::Both);
            }),
        })
    }
}

impl Connector for TlsConnector {
    fn connect(&self) -> io::Result<Transport> {
        self.connect_internal(self.connect_timeout, None)
    }

    fn connect_with_timeout(&self, timeout: Duration) -> io::Result<Transport> {
        self.connect_internal(timeout, Some(timeout))
    }

    fn connect_with_dial_timeout(&self, timeout: Duration) -> io::Result<Transport> {
        let effective = effective_dial_timeout(self.connect_timeout, timeout);
        self.connect_internal(effective, None)
    }

    fn authority(&self) -> String {
        if let Some(ov) = &self.tls.authority_override {
            if !ov.is_empty() {
                return ov.clone();
            }
        }
        let bare = strip_ipv6_brackets(&self.host);
        let host_fmt = if bare.contains(':') {
            format!("[{bare}]")
        } else {
            bare.to_string()
        };
        if self.port == 443 {
            host_fmt
        } else {
            format!("{host_fmt}:{}", self.port)
        }
    }
}

/// Unix domain socket transport.
#[cfg(unix)]
pub struct UnixConnector {
    pub path: String,
    pub authority_override: Option<String>,
}

#[cfg(unix)]
impl UnixConnector {
    pub fn new(path: String) -> Self {
        Self {
            path,
            authority_override: None,
        }
    }
}

#[cfg(unix)]
impl Connector for UnixConnector {
    fn connect(&self) -> io::Result<Transport> {
        self.connect_with_timeout(Duration::ZERO)
    }

    fn connect_with_timeout(&self, timeout: Duration) -> io::Result<Transport> {
        let s = std::os::unix::net::UnixStream::connect(&self.path)?;
        if !timeout.is_zero() {
            let _ = s.set_read_timeout(Some(timeout));
            let _ = s.set_write_timeout(Some(timeout));
        }
        let r = s.try_clone()?;
        let w = s.try_clone()?;
        if !timeout.is_zero() {
            let _ = r.set_read_timeout(Some(timeout));
            let _ = w.set_write_timeout(Some(timeout));
        }
        Ok(Transport {
            reader: Box::new(r),
            writer: Box::new(w),
            shutdown: Box::new(move || {
                let _ = s.shutdown(Shutdown::Both);
            }),
        })
    }

    fn authority(&self) -> String {
        if let Some(ov) = &self.authority_override {
            if !ov.is_empty() {
                return ov.clone();
            }
        }
        "localhost".into()
    }
}

#[derive(Default)]
struct PipeInner {
    buf: VecDeque<u8>,
    closed: bool,
}

struct Pipe {
    inner: Mutex<PipeInner>,
    cv: Condvar,
}

impl Pipe {
    fn new() -> Arc<Pipe> {
        Arc::new(Pipe {
            inner: Mutex::new(PipeInner::default()),
            cv: Condvar::new(),
        })
    }
    fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.cv.notify_all();
    }
}

struct PipeReader(Arc<Pipe>);
struct PipeWriter(Arc<Pipe>);

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut g = self.0.inner.lock().unwrap();
        loop {
            if !g.buf.is_empty() {
                let n = out.len().min(g.buf.len());
                for slot in out.iter_mut().take(n) {
                    *slot = g.buf.pop_front().unwrap();
                }
                return Ok(n);
            }
            if g.closed {
                return Ok(0);
            }
            g = self.0.cv.wait(g).unwrap();
        }
    }
}

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut g = self.0.inner.lock().unwrap();
        if g.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        g.buf.extend(data.iter().copied());
        drop(g);
        self.0.cv.notify_all();
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Creates a connected pair of in-memory transports `(a, b)`.
pub fn memory_pair() -> (Transport, Transport) {
    let a_to_b = Pipe::new();
    let b_to_a = Pipe::new();
    let mk = |rx: Arc<Pipe>, tx: Arc<Pipe>| {
        let (rx2, tx2) = (rx.clone(), tx.clone());
        Transport {
            reader: Box::new(PipeReader(rx)),
            writer: Box::new(PipeWriter(tx)),
            shutdown: Box::new(move || {
                rx2.close();
                tx2.close();
            }),
        }
    };
    (mk(b_to_a.clone(), a_to_b.clone()), mk(a_to_b, b_to_a))
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn tcp_keepalive_sets_socket_options() {
        use std::os::fd::AsRawFd;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        apply_tcp_keepalive(
            &s,
            &TcpKeepalive {
                time: Duration::from_secs(41),
                interval: Duration::from_secs(7),
                count: 5,
            },
        );
        let get = |level, name| {
            let mut v: i32 = 0;
            let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    s.as_raw_fd(),
                    level,
                    name,
                    &mut v as *mut i32 as *mut libc::c_void,
                    &mut len,
                )
            };
            assert_eq!(rc, 0);
            v
        };
        assert_ne!(get(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        assert_eq!(get(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE), 41);
        assert_eq!(get(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), 7);
        assert_eq!(get(libc::IPPROTO_TCP, libc::TCP_KEEPCNT), 5);
    }

    use super::*;
    use std::fmt::Write as _;
    use std::net::IpAddr;

    // Static Ed25519 test keypairs (seed + corresponding 32-byte public key) so TLS unit tests
    // run cleanly on every platform without external `openssl` CLI dependencies.
    const CA_KEY_SEED: [u8; 32] = [
        176, 229, 137, 180, 254, 244, 219, 30, 37, 9, 141, 60, 0, 215, 212, 19, 114, 62, 28, 146,
        32, 36, 134, 210, 186, 121, 152, 212, 56, 68, 82, 32,
    ];
    const CA_KEY_PUB: [u8; 32] = [
        25, 47, 122, 61, 198, 12, 70, 231, 116, 176, 179, 81, 152, 37, 186, 106, 68, 48, 210, 127,
        8, 80, 53, 187, 219, 65, 7, 134, 31, 8, 45, 57,
    ];
    const UNTRUSTED_CA_KEY_SEED: [u8; 32] = [
        175, 241, 70, 175, 250, 151, 127, 240, 35, 60, 165, 187, 80, 21, 142, 60, 226, 151, 32,
        131, 146, 48, 24, 105, 48, 213, 196, 144, 133, 100, 239, 201,
    ];
    const UNTRUSTED_CA_KEY_PUB: [u8; 32] = [
        225, 38, 10, 177, 88, 0, 135, 150, 68, 151, 110, 96, 241, 89, 82, 27, 250, 62, 65, 36, 174,
        191, 237, 163, 159, 240, 194, 212, 107, 153, 59, 64,
    ];
    const SERVER_KEY_SEED: [u8; 32] = [
        77, 176, 232, 241, 128, 211, 41, 39, 231, 173, 156, 62, 96, 242, 31, 154, 81, 245, 91, 160,
        189, 217, 147, 149, 199, 211, 167, 233, 236, 174, 92, 122,
    ];
    const SERVER_KEY_PUB: [u8; 32] = [
        202, 57, 5, 10, 189, 48, 15, 95, 219, 211, 156, 88, 97, 134, 5, 10, 241, 40, 30, 105, 190,
        15, 118, 101, 67, 76, 134, 118, 110, 222, 251, 174,
    ];
    const CLIENT_KEY_SEED: [u8; 32] = [
        223, 234, 50, 104, 152, 223, 199, 61, 59, 243, 197, 119, 42, 246, 209, 201, 229, 42, 148,
        103, 55, 110, 172, 91, 149, 101, 98, 97, 146, 16, 8, 186,
    ];
    const CLIENT_KEY_PUB: [u8; 32] = [
        234, 27, 228, 73, 210, 185, 45, 132, 22, 30, 254, 0, 169, 253, 50, 158, 127, 242, 208, 144,
        49, 54, 196, 236, 190, 254, 6, 170, 186, 128, 254, 41,
    ];

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if body.len() < 0x80 {
            out.push(body.len() as u8);
        } else if body.len() <= 0xFF {
            out.push(0x81);
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.push((body.len() >> 8) as u8);
            out.push((body.len() & 0xFF) as u8);
        }
        out.extend_from_slice(body);
        out
    }

    fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for p in parts {
            body.extend_from_slice(p);
        }
        der_tlv(0x30, &body)
    }

    fn der_cn(cn: &str) -> Vec<u8> {
        let oid_cn = vec![0x06, 0x03, 0x55, 0x04, 0x03];
        let val = der_tlv(0x0C, cn.as_bytes());
        let atv = der_seq(&[oid_cn, val]);
        let rdn = der_tlv(0x31, &atv);
        der_seq(&[rdn])
    }

    fn ed25519_pkcs8_der(seed: &[u8; 32]) -> Vec<u8> {
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(seed);
        der
    }

    fn ed25519_spki_der(pub_key: &[u8; 32]) -> Vec<u8> {
        let mut der = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        der.extend_from_slice(pub_key);
        der
    }

    fn to_pem(label: &str, der: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
        for chunk in der.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            b64.push(TABLE[((n >> 18) & 63) as usize] as char);
            b64.push(TABLE[((n >> 12) & 63) as usize] as char);
            b64.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            b64.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        let mut pem = format!("-----BEGIN {label}-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        let _ = writeln!(pem, "-----END {label}-----");
        pem
    }

    #[allow(clippy::too_many_arguments)]
    fn make_x509_cert(
        serial: u8,
        issuer_cn: &str,
        issuer_seed: &[u8; 32],
        subject_cn: &str,
        subject_pub: &[u8; 32],
        not_before_utc: &str,
        not_after_utc: &str,
        is_ca: bool,
        dns_sans: &[&str],
        ip_sans: &[IpAddr],
        eku_server: bool,
        eku_client: bool,
    ) -> Vec<u8> {
        let version = der_tlv(0xA0, &der_tlv(0x02, &[2])); // v3
        let serial_der = der_tlv(0x02, &[serial]);
        let alg_id = vec![0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70]; // Ed25519
        let issuer = der_cn(issuer_cn);
        let validity = der_seq(&[
            der_tlv(0x17, not_before_utc.as_bytes()),
            der_tlv(0x17, not_after_utc.as_bytes()),
        ]);
        let subject = der_cn(subject_cn);
        let spki = ed25519_spki_der(subject_pub);

        let mut exts = Vec::new();
        // BasicConstraints (2.5.29.19), critical
        let bc_val = if is_ca {
            der_seq(&[der_tlv(0x01, &[0xFF])])
        } else {
            der_seq(&[])
        };
        exts.push(der_seq(&[
            vec![0x06, 0x03, 0x55, 0x1D, 0x13],
            der_tlv(0x01, &[0xFF]),
            der_tlv(0x04, &bc_val),
        ]));
        // KeyUsage (2.5.29.15), critical
        let ku_bits = if is_ca {
            der_tlv(0x03, &[0x01, 0x06]) // keyCertSign | cRLSign
        } else {
            der_tlv(0x03, &[0x07, 0x80]) // digitalSignature
        };
        exts.push(der_seq(&[
            vec![0x06, 0x03, 0x55, 0x1D, 0x0F],
            der_tlv(0x01, &[0xFF]),
            der_tlv(0x04, &ku_bits),
        ]));
        // SubjectAlternativeName (2.5.29.17)
        if !dns_sans.is_empty() || !ip_sans.is_empty() {
            let mut names = Vec::new();
            for dns in dns_sans {
                names.push(der_tlv(0x82, dns.as_bytes()));
            }
            for ip in ip_sans {
                match ip {
                    IpAddr::V4(v4) => names.push(der_tlv(0x87, &v4.octets())),
                    IpAddr::V6(v6) => names.push(der_tlv(0x87, &v6.octets())),
                }
            }
            let san_seq = der_seq(&names);
            exts.push(der_seq(&[
                vec![0x06, 0x03, 0x55, 0x1D, 0x11],
                der_tlv(0x04, &san_seq),
            ]));
        }
        // ExtendedKeyUsage (2.5.29.37)
        if eku_server || eku_client {
            let mut oids = Vec::new();
            if eku_server {
                oids.push(vec![
                    0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01,
                ]);
            }
            if eku_client {
                oids.push(vec![
                    0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02,
                ]);
            }
            let eku_seq = der_seq(&oids);
            exts.push(der_seq(&[
                vec![0x06, 0x03, 0x55, 0x1D, 0x25],
                der_tlv(0x04, &eku_seq),
            ]));
        }
        let exts_der = der_tlv(0xA3, &der_seq(&exts));

        let tbs = der_seq(&[
            version,
            serial_der,
            alg_id.clone(),
            issuer,
            validity,
            subject,
            spki,
            exts_der,
        ]);

        let provider = tls_crypto_provider();
        let signing_key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(ed25519_pkcs8_der(issuer_seed).into()))
            .unwrap();
        let signer = signing_key
            .choose_scheme(&[rustls::SignatureScheme::ED25519])
            .unwrap();
        let sig = signer.sign(&tbs).unwrap();
        let mut sig_bits = Vec::with_capacity(sig.len() + 1);
        sig_bits.push(0x00);
        sig_bits.extend_from_slice(&sig);

        der_seq(&[tbs, alg_id, der_tlv(0x03, &sig_bits)])
    }

    fn build_server_config(
        server_cert_der: Vec<u8>,
        server_key_seed: &[u8; 32],
        client_ca_der: Option<Vec<u8>>,
        alpn: &[&[u8]],
    ) -> Arc<rustls::ServerConfig> {
        let provider = tls_crypto_provider();
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap();
        let builder = if let Some(ca_der) = client_ca_der {
            let mut client_roots = RootCertStore::empty();
            client_roots.add(CertificateDer::from(ca_der)).unwrap();
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(client_roots),
                provider,
            )
            .build()
            .unwrap();
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let mut cfg = builder
            .with_single_cert(
                vec![CertificateDer::from(server_cert_der)],
                PrivateKeyDer::Pkcs8(ed25519_pkcs8_der(server_key_seed).into()),
            )
            .unwrap();
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Arc::new(cfg)
    }

    #[test]
    fn memory_pair_moves_bytes_both_ways_and_closes() {
        let (mut a, mut b) = memory_pair();
        a.writer.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        b.reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        b.writer.write_all(b"yo").unwrap();
        let mut buf = [0u8; 2];
        a.reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"yo");
        (a.shutdown)();
        assert_eq!(b.reader.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn tcp_connector_gives_each_resolved_address_full_connect_timeout_and_falls_back() {
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let live_addr = listener.local_addr().unwrap();

        let accept_handle = std::thread::spawn(move || {
            // Tolerate stray or reset connections (e.g. a probe that lands on a recycled
            // ephemeral port): only count exchanges that complete a full ping/pong.
            let mut served = 0;
            while served < 3 {
                let (mut s, _) = listener.accept().unwrap();
                let mut got = [0u8; 4];
                if s.read_exact(&mut got).is_err() {
                    continue;
                }
                assert_eq!(&got, b"ping");
                if s.write_all(b"pong").is_ok() {
                    served += 1;
                }
            }
        });

        let blackhole_addr: SocketAddr = "[::1]:9".parse().unwrap();
        let per_addr_timeout = Duration::from_millis(40);
        let mut dialed = Vec::new();
        let mut tr = connect_addrs_with(
            [blackhole_addr, live_addr],
            per_addr_timeout,
            Some(Duration::from_millis(500)),
            None,
            |addr, timeout| {
                dialed.push((*addr, timeout));
                if *addr == blackhole_addr {
                    std::thread::sleep(Duration::from_millis(55));
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "simulated IPv6 SYN blackhole",
                    ))
                } else {
                    TcpStream::connect_timeout(addr, timeout.unwrap())
                }
            },
        )
        .unwrap();
        assert_eq!(
            dialed,
            vec![
                (blackhole_addr, Some(per_addr_timeout)),
                (live_addr, Some(per_addr_timeout)),
            ]
        );
        tr.writer.write_all(b"ping").unwrap();
        tr.writer.flush().unwrap();
        let mut reply = [0u8; 4];
        tr.reader.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
        (tr.shutdown)();

        // Simulate a refused first address instead of binding and dropping a real listener:
        // on macOS the freed ephemeral port can be recycled by a parallel test's listener, so
        // the "closed" dial would succeed and later be reset (ECONNRESET), making the test flaky.
        let closed_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let mut tr2 = connect_addrs_with(
            [closed_addr, live_addr],
            Duration::from_millis(500),
            Some(Duration::from_millis(500)),
            None,
            |addr, timeout| {
                if *addr == closed_addr {
                    Err(io::Error::from(io::ErrorKind::ConnectionRefused))
                } else {
                    TcpStream::connect_timeout(addr, timeout.unwrap())
                }
            },
        )
        .unwrap();
        tr2.writer.write_all(b"ping").unwrap();
        tr2.writer.flush().unwrap();
        tr2.reader.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
        (tr2.shutdown)();

        let conn = TcpConnector::new(
            "localhost".into(),
            live_addr.port(),
            Duration::from_millis(500),
        );
        let mut tr3 = conn
            .connect_with_timeout(Duration::from_millis(500))
            .unwrap();
        tr3.writer.write_all(b"ping").unwrap();
        tr3.writer.flush().unwrap();
        tr3.reader.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
        (tr3.shutdown)();

        accept_handle.join().unwrap();
    }

    #[test]
    fn tls_config_validates_files_and_mtls_pair() {
        let cfg = TlsConfig {
            ca_certificate: Some(PathBuf::from("/nonexistent/ca.pem")),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        let dir = std::env::temp_dir().join(format!("zel-tls-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("client.crt");
        std::fs::write(&cert, "dummy").unwrap();
        let half = TlsConfig {
            client_certificate: Some(cert),
            client_key: None,
            ..Default::default()
        };
        assert!(half.validate().unwrap_err().contains("together"));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(resolve_verify_peer("[::1]", None), "::1");
        assert!(resolve_verify_peer("[::1]", None).parse::<IpAddr>().is_ok());
        assert_eq!(resolve_verify_peer("127.0.0.1", Some("[::1]:9443")), "::1");
        assert_eq!(
            resolve_verify_peer("127.0.0.1", Some("override.example.com:9443")),
            "override.example.com"
        );
    }

    #[test]
    fn tls_connect_with_timeout_bounds_hanging_server() {
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let _accepted = listener.accept().ok();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let conn = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(10),
            alpn: Some("h2".into()),
            tls: TlsConfig::default(),
            unix_proxy: None,
        };
        let start = Instant::now();
        let err = match conn.connect_with_timeout(Duration::from_millis(250)) {
            Ok(_) => panic!("expected handshake against hanging server to time out"),
            Err(e) => e,
        };
        let elapsed = start.elapsed();
        let _ = done_tx.send(());
        let _ = server.join();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err: {err}");
        assert!(
            err.to_string().to_ascii_lowercase().contains("timed out"),
            "unexpected error: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "handshake timeout took too long: {elapsed:?}"
        );
    }

    #[test]
    fn tls_native_mtls_alpn_hostname_untrusted_and_expired_verification() {
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let port = listener.local_addr().unwrap().port();

        let ca_der = make_x509_cert(
            1,
            "ZelTestCA",
            &CA_KEY_SEED,
            "ZelTestCA",
            &CA_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            true,
            &[],
            &[],
            false,
            false,
        );
        let untrusted_ca_der = make_x509_cert(
            2,
            "ZelUntrustedCA",
            &UNTRUSTED_CA_KEY_SEED,
            "ZelUntrustedCA",
            &UNTRUSTED_CA_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            true,
            &[],
            &[],
            false,
            false,
        );
        let srv_der = make_x509_cert(
            3,
            "ZelTestCA",
            &CA_KEY_SEED,
            "localhost",
            &SERVER_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            false,
            &["localhost", "override.zel.test"],
            &["127.0.0.1".parse().unwrap()],
            true,
            false,
        );
        let cli_der = make_x509_cert(
            4,
            "ZelTestCA",
            &CA_KEY_SEED,
            "zel-client",
            &CLIENT_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            false,
            &[],
            &[],
            false,
            true,
        );

        let dir = std::env::temp_dir().join(format!("zel-mtls-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca_pem = dir.join("ca.pem");
        let untrusted_ca_pem = dir.join("untrusted-ca.pem");
        let cli_crt_pem = dir.join("client.pem");
        let cli_key_pem = dir.join("client.key");
        std::fs::write(&ca_pem, to_pem("CERTIFICATE", &ca_der)).unwrap();
        std::fs::write(&untrusted_ca_pem, to_pem("CERTIFICATE", &untrusted_ca_der)).unwrap();
        std::fs::write(&cli_crt_pem, to_pem("CERTIFICATE", &cli_der)).unwrap();
        std::fs::write(
            &cli_key_pem,
            to_pem("PRIVATE KEY", &ed25519_pkcs8_der(&CLIENT_KEY_SEED)),
        )
        .unwrap();

        let srv_cfg = build_server_config(srv_der, &SERVER_KEY_SEED, Some(ca_der), &[b"h2"]);
        let server_thread = std::thread::spawn(move || {
            // Serve 5 connections:
            // 1) valid mTLS + authority_override + ALPN h2
            // 2) valid mTLS + direct IP SAN (127.0.0.1)
            // 3) wrong hostname (client aborts during handshake)
            // 4) untrusted CA (client aborts during handshake)
            // 5) missing client cert (server rejects mTLS)
            for idx in 0..5 {
                let (mut tcp, _) = listener.accept().unwrap();
                let mut conn = rustls::ServerConnection::new(srv_cfg.clone()).unwrap();
                if idx < 2 {
                    {
                        let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                        let mut buf = [0u8; 15];
                        stream.read_exact(&mut buf).unwrap();
                        assert_eq!(&buf, b"ping-over-mtls\n");
                        assert_eq!(stream.conn.alpn_protocol(), Some(&b"h2"[..]));
                        stream.write_all(b"pong-over-mtls\n").unwrap();
                        stream.flush().unwrap();
                    }
                    conn.send_close_notify();
                    let _ = conn.write_tls(&mut tcp);
                } else {
                    let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                    let mut sink = [0u8; 16];
                    let _ = stream.read(&mut sink);
                }
            }
        });

        // 1) Valid mTLS with custom CA, authority_override DNS SAN, and ALPN h2.
        let tls_conn = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem.clone()),
                client_certificate: Some(cli_crt_pem.clone()),
                client_key: Some(cli_key_pem.clone()),
                authority_override: Some("override.zel.test:8443".into()),
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let mut tr = tls_conn.connect().unwrap();
        tr.writer.write_all(b"ping-over-mtls\n").unwrap();
        tr.writer.flush().unwrap();
        let mut got = [0u8; 15];
        tr.reader.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pong-over-mtls\n");
        (tr.shutdown)();

        // 2) Valid mTLS verifying IP SAN `127.0.0.1` directly without authority_override.
        let ip_conn = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem.clone()),
                client_certificate: Some(cli_crt_pem.clone()),
                client_key: Some(cli_key_pem.clone()),
                authority_override: None,
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let mut tr_ip = ip_conn.connect().unwrap();
        tr_ip.writer.write_all(b"ping-over-mtls\n").unwrap();
        tr_ip.writer.flush().unwrap();
        tr_ip.reader.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pong-over-mtls\n");
        (tr_ip.shutdown)();

        // 3) Wrong hostname must fail synchronously during connect().
        let bad_host = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem.clone()),
                client_certificate: Some(cli_crt_pem.clone()),
                client_key: Some(cli_key_pem.clone()),
                authority_override: Some("wrong-host.example.com".into()),
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let bad_err = bad_host
            .connect()
            .err()
            .expect("hostname mismatch must fail");
        assert!(
            bad_err
                .to_string()
                .to_ascii_lowercase()
                .contains("notvalidforname")
                || bad_err
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("certificate"),
            "unexpected hostname error: {bad_err}"
        );

        // 4) Untrusted CA bundle must fail synchronously during connect().
        let untrusted = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(untrusted_ca_pem),
                client_certificate: Some(cli_crt_pem),
                client_key: Some(cli_key_pem),
                authority_override: Some("localhost".into()),
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let untrusted_err = untrusted.connect().err().expect("untrusted CA must fail");
        assert!(
            untrusted_err
                .to_string()
                .to_ascii_lowercase()
                .contains("unknownissuer")
                || untrusted_err
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("certificate"),
            "unexpected untrusted CA error: {untrusted_err}"
        );

        // 5) Missing client cert on mTLS server must fail (either during connect or on first read
        //    when the TLS 1.3 CertificateRequired alert arrives).
        let no_client_cert = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem.clone()),
                client_certificate: None,
                client_key: None,
                authority_override: Some("localhost".into()),
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let mtls_rejected = match no_client_cert.connect() {
            Err(_) => true,
            Ok(mut tr) => {
                let _ = tr.writer.write_all(b"hello");
                let mut b = [0u8; 1];
                tr.reader.read(&mut b).is_err()
            }
        };
        assert!(mtls_rejected, "mTLS server must reject missing client cert");
        server_thread.join().unwrap();

        // 6) Expired server certificate must fail synchronously during connect().
        let exp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let exp_port = exp_listener.local_addr().unwrap().port();
        let expired_srv_der = make_x509_cert(
            5,
            "ZelTestCA",
            &CA_KEY_SEED,
            "localhost",
            &SERVER_KEY_PUB,
            "100101000000Z",
            "200101000000Z",
            false,
            &["localhost"],
            &[],
            true,
            false,
        );
        let exp_cfg = build_server_config(expired_srv_der, &SERVER_KEY_SEED, None, &[b"h2"]);
        let exp_thread = std::thread::spawn(move || {
            let (mut tcp, _) = exp_listener.accept().unwrap();
            let mut conn = rustls::ServerConnection::new(exp_cfg).unwrap();
            let mut sink = [0u8; 8];
            let _ = rustls::Stream::new(&mut conn, &mut tcp).read(&mut sink);
        });
        let exp_conn = TlsConnector {
            host: "127.0.0.1".into(),
            port: exp_port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem),
                client_certificate: None,
                client_key: None,
                authority_override: Some("localhost".into()),
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let exp_err = exp_conn.connect().err().expect("expired cert must fail");
        assert!(
            exp_err.to_string().to_ascii_lowercase().contains("expired")
                || exp_err
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("certificate"),
            "unexpected expired cert error: {exp_err}"
        );
        exp_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_native_full_duplex_http2_streaming_no_deadlock() {
        use crate::http2::{Conn, Event, LocalSettings};

        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let port = listener.local_addr().unwrap().port();

        let ca_der = make_x509_cert(
            10,
            "ZelH2CA",
            &CA_KEY_SEED,
            "ZelH2CA",
            &CA_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            true,
            &[],
            &[],
            false,
            false,
        );
        let srv_der = make_x509_cert(
            11,
            "ZelH2CA",
            &CA_KEY_SEED,
            "localhost",
            &SERVER_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            false,
            &["localhost"],
            &[],
            true,
            false,
        );

        let dir = std::env::temp_dir().join(format!("zel-h2-tls-duplex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca_pem = dir.join("ca.pem");
        std::fs::write(&ca_pem, to_pem("CERTIFICATE", &ca_der)).unwrap();

        let srv_cfg = build_server_config(srv_der, &SERVER_KEY_SEED, None, &[b"h2"]);
        let (client_done_tx, client_done_rx) = std::sync::mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let _ = tcp.set_nodelay(true);
            let mut srv_tls = rustls::ServerConnection::new(srv_cfg).unwrap();
            while srv_tls.is_handshaking() {
                srv_tls.complete_io(&mut tcp).unwrap();
            }
            while srv_tls.wants_write() {
                srv_tls.write_tls(&mut tcp).unwrap();
            }
            // Bridge TLS server socket to an in-memory Transport for http2::Conn::server_from.
            let (h2_tr, mut bridge_tr) = memory_pair();
            let tcp_clone = tcp.try_clone().unwrap();
            let srv_tls = Arc::new(Mutex::new(srv_tls));
            let srv_w = Arc::new(Mutex::new(tcp_clone));
            let srv_tls_r = srv_tls.clone();
            let srv_w_r = srv_w.clone();
            let r_pump = std::thread::spawn(move || {
                let mut raw = [0u8; 16 * 1024];
                let mut plain = [0u8; 16 * 1024];
                let mut drain_plain = |bridge_w: &mut Box<dyn Write + Send>| -> bool {
                    loop {
                        let res = srv_tls_r.lock().unwrap().reader().read(&mut plain);
                        match res {
                            Ok(0) => return false,
                            Ok(k) => {
                                if bridge_w.write_all(&plain[..k]).is_err() {
                                    return false;
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                            Err(_) => return false,
                        }
                    }
                };
                if !drain_plain(&mut bridge_tr.writer) {
                    (bridge_tr.shutdown)();
                    return;
                }
                loop {
                    let n = match tcp.read(&mut raw) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let mut pos = 0;
                    while pos < n {
                        let wants_write = {
                            let mut c = srv_tls_r.lock().unwrap();
                            let mut slice = &raw[pos..n];
                            let fed = match c.read_tls(&mut slice) {
                                Ok(fed) => fed,
                                Err(_) => {
                                    drop(c);
                                    (bridge_tr.shutdown)();
                                    return;
                                }
                            };
                            pos += fed;
                            if c.process_new_packets().is_err() {
                                drop(c);
                                (bridge_tr.shutdown)();
                                return;
                            }
                            c.wants_write()
                        };
                        if wants_write {
                            // Hold `srv_w_r` across draining `write_tls` and writing to the socket
                            // so concurrent `w_pump` writes can never reorder TLS records.
                            if let Ok(mut ws) = srv_w_r.lock() {
                                let mut out_ctrl = Vec::new();
                                {
                                    let mut c = srv_tls_r.lock().unwrap();
                                    while c.wants_write() {
                                        let _ = c.write_tls(&mut out_ctrl);
                                    }
                                }
                                if !out_ctrl.is_empty() {
                                    let _ = ws.write_all(&out_ctrl);
                                }
                            }
                        }
                        if !drain_plain(&mut bridge_tr.writer) {
                            (bridge_tr.shutdown)();
                            return;
                        }
                    }
                }
                (bridge_tr.shutdown)();
            });
            let w_pump = std::thread::spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match bridge_tr.reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => {
                            let mut ws = srv_w.lock().unwrap();
                            let mut enc = Vec::new();
                            {
                                let mut c = srv_tls.lock().unwrap();
                                if c.writer().write_all(&buf[..k]).is_err() {
                                    break;
                                }
                                while c.wants_write() {
                                    let _ = c.write_tls(&mut enc);
                                }
                            }
                            if !enc.is_empty() && ws.write_all(&enc).is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            let (h2_srv, incoming) = Conn::server_from(h2_tr, LocalSettings::default()).unwrap();
            let mut handlers = Vec::new();
            for _ in 0..4 {
                let st = incoming.recv().unwrap();
                handlers.push(std::thread::spawn(move || {
                    let mut body = Vec::new();
                    loop {
                        match st.recv(None).unwrap() {
                            Event::Headers(_) | Event::Trailers(_) => {}
                            Event::Data(d) => body.extend_from_slice(&d),
                            Event::End => break,
                            Event::Reset(c) => panic!("unexpected stream reset {c}"),
                        }
                    }
                    st.send_headers(&[(":status".into(), "200".into())], false)
                        .unwrap();
                    st.send_data(&body, true, None).unwrap();
                }));
            }
            for h in handlers {
                h.join().unwrap();
            }
            // Wait until the client has finished receiving all echoed responses before closing so
            // slow/unoptimized builds never tear down the TLS socket mid-transfer.
            let _ = client_done_rx.recv_timeout(Duration::from_secs(30));
            h2_srv.close();
            let _ = r_pump.join();
            let _ = w_pump.join();
        });

        let tls_conn = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem),
                client_certificate: None,
                client_key: None,
                authority_override: Some("localhost".into()),
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let tr = tls_conn.connect().unwrap();
        let h2_cli = Arc::new(Conn::client_from(tr, LocalSettings::default()).unwrap());

        // Drive 4 concurrent full-duplex HTTP/2 streams simultaneously over the single TLS
        // Transport with 64 KiB payloads each to verify concurrent reader & writer threads never
        // deadlock.
        let mut workers = Vec::new();
        for i in 0u8..4 {
            let cli = h2_cli.clone();
            workers.push(std::thread::spawn(move || {
                let payload = vec![0x40 + i; 64 * 1024];
                let st = cli
                    .open_stream(
                        &[
                            (":method".into(), "POST".into()),
                            (":scheme".into(), "https".into()),
                            (":authority".into(), "localhost".into()),
                            (":path".into(), format!("/echo/{i}")),
                        ],
                        false,
                    )
                    .unwrap();
                st.send_data(&payload, true, None).unwrap();
                let mut got_status = false;
                let mut echoed = Vec::new();
                loop {
                    match st.recv(None).unwrap() {
                        Event::Headers(h) => {
                            if h.iter().any(|(k, v)| k == ":status" && v == "200") {
                                got_status = true;
                            }
                        }
                        Event::Trailers(_) => {}
                        Event::Data(d) => echoed.extend_from_slice(&d),
                        Event::End => break,
                        Event::Reset(c) => panic!("unexpected reset {c}"),
                    }
                }
                assert!(got_status);
                assert_eq!(echoed, payload);
            }));
        }
        for w in workers {
            w.join().unwrap();
        }
        h2_cli.close();
        let _ = client_done_tx.send(());
        server_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn tls_native_unix_socket_proxy() {
        let dir = std::env::temp_dir().join(format!("zel-tls-unix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let candidate_sock = dir.join("proxy.sock");
        // Bazel's sandbox `TEST_TMPDIR` can exceed the ~104-byte Unix `sun_path` limit; fall back
        // to `/tmp` for the socket file when `temp_dir()` is too long.
        let sock_path = if candidate_sock.as_os_str().len() >= 96 {
            std::path::PathBuf::from("/tmp").join(format!("zel-tls-u-{}.sock", std::process::id()))
        } else {
            candidate_sock
        };
        let _ = std::fs::remove_file(&sock_path);
        let listener = match std::os::unix::net::UnixListener::bind(&sock_path) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let _ = std::fs::remove_file(&sock_path);
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => panic!("{e}"),
        };

        let ca_der = make_x509_cert(
            20,
            "ZelUnixCA",
            &CA_KEY_SEED,
            "ZelUnixCA",
            &CA_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            true,
            &[],
            &[],
            false,
            false,
        );
        let srv_der = make_x509_cert(
            21,
            "ZelUnixCA",
            &CA_KEY_SEED,
            "remote.internal",
            &SERVER_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            false,
            &["remote.internal"],
            &[],
            true,
            false,
        );
        let ca_pem = dir.join("ca.pem");
        std::fs::write(&ca_pem, to_pem("CERTIFICATE", &ca_der)).unwrap();

        let srv_cfg = build_server_config(srv_der, &SERVER_KEY_SEED, None, &[b"h2"]);
        let srv_thread = std::thread::spawn(move || {
            let (mut unix_stream, _) = listener.accept().unwrap();
            let mut conn = rustls::ServerConnection::new(srv_cfg).unwrap();
            {
                let mut tls = rustls::Stream::new(&mut conn, &mut unix_stream);
                let mut req = [0u8; 4];
                tls.read_exact(&mut req).unwrap();
                assert_eq!(&req, b"unix");
                tls.write_all(b"ok!!").unwrap();
                tls.flush().unwrap();
            }
            conn.send_close_notify();
            let _ = conn.write_tls(&mut unix_stream);
        });

        let tls_conn = TlsConnector {
            host: "remote.internal".into(),
            port: 443,
            connect_timeout: Duration::from_secs(5),
            alpn: Some("h2".into()),
            tls: TlsConfig {
                ca_certificate: Some(ca_pem),
                client_certificate: None,
                client_key: None,
                authority_override: None,
                tcp_keepalive: None,
            },
            unix_proxy: Some(sock_path.to_string_lossy().into_owned()),
        };
        let mut tr = tls_conn.connect().unwrap();
        tr.writer.write_all(b"unix").unwrap();
        tr.writer.flush().unwrap();
        let mut resp = [0u8; 4];
        tr.reader.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"ok!!");
        (tr.shutdown)();
        srv_thread.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_reader_returns_eof_when_peer_closes_without_close_notify() {
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let port = listener.local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!(
            "zel-tls-unclean-eof-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let ca_der = make_x509_cert(
            30,
            "ZelEofCA",
            &CA_KEY_SEED,
            "ZelEofCA",
            &CA_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            true,
            &[],
            &[],
            false,
            false,
        );
        let srv_der = make_x509_cert(
            31,
            "ZelEofCA",
            &CA_KEY_SEED,
            "127.0.0.1",
            &SERVER_KEY_PUB,
            "200101000000Z",
            "491231235959Z",
            false,
            &[],
            &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
            true,
            false,
        );
        let ca_pem = dir.join("ca.pem");
        std::fs::write(&ca_pem, to_pem("CERTIFICATE", &ca_der)).unwrap();
        let srv_cfg = build_server_config(srv_der, &SERVER_KEY_SEED, None, &[]);

        let srv = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut conn = rustls::ServerConnection::new(srv_cfg).unwrap();
            {
                let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                let mut req = [0u8; 4];
                stream.read_exact(&mut req).unwrap();
                assert_eq!(&req, b"GET ");
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello").unwrap();
                stream.flush().unwrap();
            }
            // Drop TCP connection without sending TLS close_notify.
            drop(tcp);
        });

        let tls_conn = TlsConnector {
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(5),
            alpn: None,
            tls: TlsConfig {
                ca_certificate: Some(ca_pem),
                client_certificate: None,
                client_key: None,
                authority_override: None,
                tcp_keepalive: None,
            },
            unix_proxy: None,
        };
        let mut tr = tls_conn.connect().unwrap();
        tr.writer.write_all(b"GET ").unwrap();
        tr.writer.flush().unwrap();
        let mut body = Vec::new();
        tr.reader.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"HTTP/1.1 200 OK\r\n\r\nhello");
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
