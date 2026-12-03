//! Connects to each host with the TLS crypto of the client and prints the
//! TLS version and the key exchange group that the server chose.
//! Usage: cargo run --example tls_group -- ingest.geared.team cloudflare.com

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

fn main() {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(geared::tls_provider())
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let config = Arc::new(config);
    let offered: Vec<_> = config
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|g| format!("{:?}", g.name()))
        .collect();
    println!("offered: {}", offered.join(", "));
    for host in std::env::args().skip(1) {
        match check(&host, config.clone()) {
            Ok((version, group)) => println!("{host}: {version}, {group}"),
            Err(e) => println!("{host}: error: {e}"),
        }
    }
}

fn check(host: &str, config: Arc<rustls::ClientConfig>) -> Result<(String, String), String> {
    let name = host.to_string().try_into().map_err(|e| format!("{e}"))?;
    let mut conn = rustls::ClientConnection::new(config, name).map_err(|e| e.to_string())?;
    let mut sock = TcpStream::connect((host, 443)).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    let request = format!("HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    tls.write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut answer = vec![];
    let _ = tls.read_to_end(&mut answer);
    let version = format!("{:?}", conn.protocol_version().ok_or("no TLS version")?);
    let group = format!(
        "{:?}",
        conn.negotiated_key_exchange_group()
            .ok_or("no key exchange group")?
            .name()
    );
    Ok((version, group))
}
