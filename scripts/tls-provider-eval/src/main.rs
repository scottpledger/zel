use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Instant;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};

const HANDSHAKES: usize = 100;
const WARMUP: usize = 10;
const TRANSFERS: usize = 3;
const SIZE: usize = 64 * 1024 * 1024;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cert = CertificateDer::from(std::fs::read("server.der")?);
    let ca = CertificateDer::from(std::fs::read("ca.der")?);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(std::fs::read("server-key.der")?));
    let server = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)?,
    );
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let thread = std::thread::spawn(move || {
        let body = vec![0x5a; 64 * 1024];
        for socket in listener
            .incoming()
            .take(3 * (WARMUP + HANDSHAKES + TRANSFERS))
        {
            let connection = ServerConnection::new(server.clone()).unwrap();
            let mut stream = StreamOwned::new(connection, socket.unwrap());
            let mut request = String::new();
            BufReader::new(&mut stream).read_line(&mut request).unwrap();
            let bulk = request.starts_with("GET /blob ");
            let len = if bulk { SIZE } else { 0 };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if bulk {
                for _ in 0..SIZE / body.len() {
                    stream.write_all(&body).unwrap();
                }
            }
            stream.flush().unwrap();
        }
    });
    for (name, mut provider) in [
        ("rustcrypto-0.0.2-alpha", rustls_rustcrypto::provider()),
        ("ring", rustls::crypto::ring::default_provider()),
        ("aws-lc-rs", rustls::crypto::aws_lc_rs::default_provider()),
    ] {
        provider
            .cipher_suites
            .retain(|suite| suite.suite() == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256);
        provider
            .kx_groups
            .retain(|group| group.name() == rustls::NamedGroup::X25519);
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone())?;
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        let config = Arc::new(config);
        let mut timings = Vec::new();
        let mut throughputs = Vec::new();
        for i in 0..(WARMUP + HANDSHAKES + TRANSFERS) {
            let mut conn = ClientConnection::new(
                config.clone(),
                ServerName::try_from("localhost")?.to_owned(),
            )?;
            let mut tcp = TcpStream::connect(addr)?;
            let start = Instant::now();
            while conn.is_handshaking() {
                conn.complete_io(&mut tcp)?;
            }
            let handshake = start.elapsed().as_secs_f64() * 1000.0;
            if i == 0 {
                println!(
                    "{name}: protocol={:?} cipher={:?} key_exchange={:?}",
                    conn.protocol_version(),
                    conn.negotiated_cipher_suite().map(|s| s.suite()),
                    conn.negotiated_key_exchange_group().map(|g| g.name())
                );
            }
            let mut stream = StreamOwned::new(conn, tcp);
            let bulk = i >= WARMUP + HANDSHAKES;
            write!(
                stream,
                "GET /{} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                if bulk { "blob" } else { "ping" }
            )?;
            stream.flush()?;
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line)?;
                if line == "\r\n" {
                    break;
                }
                if line.is_empty() {
                    return Err("unexpected EOF in headers".into());
                }
            }
            if bulk {
                let start = Instant::now();
                let mut buf = [0u8; 65536];
                let mut read = 0;
                while read < SIZE {
                    let n = reader.read(&mut buf[..(SIZE - read).min(65536)])?;
                    if n == 0 {
                        return Err("unexpected EOF in body".into());
                    }
                    if buf[..n].iter().any(|b| *b != 0x5a) {
                        return Err("body corruption".into());
                    }
                    read += n;
                }
                throughputs.push(SIZE as f64 / (1024.0 * 1024.0) / start.elapsed().as_secs_f64());
            } else if i >= WARMUP {
                timings.push(handshake);
            }
        }
        timings.sort_by(f64::total_cmp);
        println!("{name}: full handshake ms median={:.3} p95={:.3}, n={HANDSHAKES}; HTTPS 64MiB download MiB/s={throughputs:?}",
            timings[HANDSHAKES / 2], timings[HANDSHAKES * 95 / 100 - 1]);
    }
    thread.join().unwrap();
    Ok(())
}
