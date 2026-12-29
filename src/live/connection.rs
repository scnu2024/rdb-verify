//! Narrow RESP2 transport. No command from a dump or a peer is executed.
//! Peer error text is deliberately not included in diagnostics.
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use super::{Config, Endpoint};
use crate::{Unsupported, wire};

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

struct Timed<T> {
    socket: T,
    until: Instant,
}
impl<T> Timed<T> {
    fn remaining(&self) -> io::Result<()> {
        if crate::interrupted() {
            return Err(io::Error::other("interrupted"));
        }
        if Instant::now() >= self.until {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "live capture deadline exceeded",
            ))
        } else {
            Ok(())
        }
    }
}
impl<T: Read> Read for Timed<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.remaining()?;
        self.socket.read(buf)
    }
}
impl<T: Write> Write for Timed<T> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.remaining()?;
        self.socket.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.remaining()?;
        self.socket.flush()
    }
}

fn tls_config(cfg: &Config) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    if let Some(ca) = &cfg.ca_cert {
        let pem = fs::read(ca).context("cannot read CA bundle")?;
        for cert in CertificateDer::pem_slice_iter(&pem) {
            roots.add(cert.context("invalid PEM certificate")?)?;
        }
        ensure!(!roots.is_empty(), "empty CA bundle");
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let builder = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots);
    match (&cfg.client_cert, &cfg.client_key) {
        (Some(cert), Some(key)) => {
            let certs = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
            let key = PrivateKeyDer::from_pem_file(key).context("cannot read client key")?;
            Ok(builder.with_client_auth_cert(certs, key)?)
        }
        (None, None) => Ok(builder.with_no_client_auth()),
        _ => bail!("provide both client certificate and key"),
    }
}

fn address(url: &str) -> Result<(&str, u16, bool)> {
    let (authority, tls) = if let Some(t) = url.strip_prefix("rediss://") {
        (t, true)
    } else {
        (
            url.strip_prefix("redis://")
                .context("expected rediss://host:port, redis://loopback:port or unix:///path")?,
            false,
        )
    };
    ensure!(
        !authority.contains(['@', '/', '?', '#', '%']) && !authority.contains(char::is_whitespace),
        "credentials, DB paths and options are forbidden in the URL"
    );
    let (host, port) = authority
        .rsplit_once(':')
        .context("an explicit port is required")?;
    let host = if host.starts_with('[') {
        host.strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .context("invalid IPv6 brackets")?
    } else {
        ensure!(!host.contains(':'), "IPv6 addresses need brackets");
        host
    };
    let port: u16 = port.parse().context("invalid port")?;
    ensure!(!host.is_empty() && port > 0, "invalid host or port");
    Ok((host, port, tls))
}

fn transport(url: &str, cfg: &Config, until: Instant) -> Result<Box<dyn Stream>> {
    let timeout =
        Duration::from_millis(cfg.timeout_ms).min(until.saturating_duration_since(Instant::now()));
    ensure!(!timeout.is_zero(), "live capture deadline exceeded");
    #[cfg(unix)]
    if let Some(path) = url.strip_prefix("unix://") {
        ensure!(
            path.starts_with('/'),
            "provide an absolute Unix socket path"
        );
        let socket = std::os::unix::net::UnixStream::connect(path)?;
        socket.set_read_timeout(Some(timeout))?;
        socket.set_write_timeout(Some(timeout))?;
        return Ok(Box::new(Timed { socket, until }));
    }
    let (host, port, tls) = address(url)?;
    ensure!(
        tls || (cfg.ca_cert.is_none() && cfg.client_cert.is_none() && cfg.client_key.is_none()),
        "TLS options require rediss://"
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let name = host.to_owned();
    std::thread::Builder::new()
        .name("redis-dns".into())
        .spawn(move || {
            let _ = tx.send(
                (name.as_str(), port)
                    .to_socket_addrs()
                    .map(|it| it.take(32).collect::<Vec<_>>()),
            );
        })?;
    let addresses = rx.recv_timeout(timeout).context("DNS lookup timed out")??;
    ensure!(!addresses.is_empty(), "no addresses resolved");
    ensure!(
        tls || addresses.iter().all(|addr| addr.ip().is_loopback()),
        "plaintext TCP is restricted to loopback, use rediss:// for remote Redis"
    );
    let mut socket = None;
    for addr in addresses {
        let budget = timeout.min(until.saturating_duration_since(Instant::now()));
        if budget.is_zero() {
            break;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&addr, budget) {
            socket = Some(stream);
            break;
        }
    }
    let stream = socket.context("could not connect to Redis")?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let socket = Timed {
        socket: stream,
        until,
    };
    if !tls {
        return Ok(Box::new(socket));
    }
    let server = ServerName::try_from(host.to_owned()).context("invalid TLS server name")?;
    let conn = ClientConnection::new(Arc::new(tls_config(cfg)?), server)?;
    Ok(Box::new(StreamOwned::new(conn, socket)))
}

pub(super) enum Reply {
    Bytes(Vec<u8>),
    Int(i64),
    Missing,
    Array(Vec<Reply>),
}
impl Reply {
    pub fn bytes(self) -> Result<Vec<u8>> {
        if let Self::Bytes(b) = self {
            Ok(b)
        } else {
            bail!("expected a byte string")
        }
    }
    pub fn array(self) -> Result<Vec<Self>> {
        if let Self::Array(v) = self {
            Ok(v)
        } else {
            bail!("expected an array")
        }
    }
    pub fn int(self) -> Result<i64> {
        if let Self::Int(n) = self {
            Ok(n)
        } else {
            bail!("expected an integer")
        }
    }
}

fn read_response(r: &mut impl BufRead, budget: &mut usize, depth: u8) -> Result<Reply> {
    ensure!(depth <= 4, "excessive RESP nesting");
    let line = wire::line(r, 1024)?;
    let (&tag, rest) = line.split_first().context("empty RESP header")?;
    match tag {
        b'+' => Ok(Reply::Bytes(rest.to_vec())),
        b'-' => {
            let code = rest.split(|c| *c == b' ').next().unwrap_or_default();
            let kind = match code {
                b"NOAUTH" | b"WRONGPASS" => "authentication failed",
                b"NOPERM" => "insufficient ACL permissions",
                b"MOVED" | b"ASK" | b"CLUSTERDOWN" => bail!(Unsupported("cluster redirect".into())),
                b"LOADING" | b"BUSY" | b"MASTERDOWN" | b"TRYAGAIN" => {
                    bail!(Unsupported("Redis is not ready".into()))
                }
                _ => "command failed",
            };
            bail!("Redis {kind} (reply suppressed)")
        }
        b':' => Ok(Reply::Int(std::str::from_utf8(rest)?.parse()?)),
        b'$' | b'*' if rest == b"-1" => Ok(Reply::Missing),
        b'$' => {
            let n = usize::try_from(wire::number(rest)?)?;
            *budget = budget
                .checked_sub(n)
                .context("Redis reply exceeds configured size")?;
            Ok(Reply::Bytes(wire::bulk(r, n)?))
        }
        b'*' => {
            let n = usize::try_from(wire::number(rest)?)?;
            ensure!(n <= 1_048_576, "excessive RESP array size");
            *budget = budget
                .checked_sub(n * size_of::<Reply>())
                .context("Redis array exceeds configured size")?;
            let mut out = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                out.push(read_response(r, budget, depth + 1)?);
            }
            Ok(Reply::Array(out))
        }
        _ => bail!("invalid RESP reply type"),
    }
}

fn encode(buf: &mut Vec<u8>, args: &[&[u8]]) -> Result<()> {
    write!(buf, "*{}\r\n", args.len())?;
    for arg in args {
        write!(buf, "${}\r\n", arg.len())?;
        buf.extend(*arg);
        buf.extend(b"\r\n");
    }
    Ok(())
}

pub(super) struct Connection {
    inner: BufReader<Box<dyn Stream>>,
    cap: usize,
}

impl Connection {
    pub fn connect(endpoint: &Endpoint, cfg: &Config, until: Instant, cap: usize) -> Result<Self> {
        let mut conn = Self {
            inner: BufReader::new(transport(&endpoint.url, cfg, until)?),
            cap,
        };
        if let Some(env) = &endpoint.password_env {
            ensure!(
                !env.is_empty() && env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "invalid environment variable name"
            );
            let password = std::env::var(env)
                .map_err(|_| anyhow::anyhow!("credential variable is missing or invalid"))?;
            ensure!(!password.is_empty(), "empty password");
            if let Some(u) = &endpoint.user {
                conn.expect_ok(&[b"AUTH", u.as_bytes(), password.as_bytes()])?;
            } else {
                conn.expect_ok(&[b"AUTH", password.as_bytes()])?;
            }
        } else {
            ensure!(
                endpoint.user.is_none(),
                "username requires a password environment variable"
            );
        }
        Ok(conn)
    }
    fn send(&mut self, buf: &[u8]) -> Result<()> {
        let stream = self.inner.get_mut();
        stream.write_all(buf)?;
        stream.flush()?;
        Ok(())
    }
    fn reply(&mut self) -> Result<Reply> {
        let mut left = self.cap;
        read_response(&mut self.inner, &mut left, 0)
    }
    pub fn command(&mut self, words: &[&[u8]]) -> Result<Reply> {
        let mut buf = vec![];
        encode(&mut buf, words)?;
        self.send(&buf)?;
        self.reply()
    }
    pub fn expect_ok(&mut self, args: &[&[u8]]) -> Result<()> {
        ensure!(self.command(args)?.bytes()? == b"OK", "expected Redis OK");
        Ok(())
    }
    /// Keep each DUMP and its absolute expiration in a read-only transaction.
    /// Pipeline only the request bytes and consume one transaction at a time.
    pub fn objects(
        &mut self,
        keys: &[Vec<u8>],
        mut consume: impl FnMut(&[u8], Vec<u8>, Option<u64>) -> Result<()>,
    ) -> Result<()> {
        let mut buf = vec![];
        for key in keys {
            encode(&mut buf, &[b"MULTI"])?;
            encode(&mut buf, &[b"DUMP", key])?;
            encode(&mut buf, &[b"PEXPIRETIME", key])?;
            encode(&mut buf, &[b"EXEC"])?;
        }
        self.send(&buf)?;
        for key in keys {
            for response in [b"OK".as_slice(), b"QUEUED", b"QUEUED"] {
                ensure!(
                    self.reply()?.bytes()? == response,
                    "bad transaction acknowledgement"
                );
            }
            let mut pair = self.reply()?.array()?;
            ensure!(pair.len() == 2, "incomplete read transaction");
            let expiry = pair.pop().unwrap().int()?;
            let data = pair.pop().unwrap();
            if expiry == -2 || matches!(data, Reply::Missing) {
                bail!(super::Unstable("a scanned key disappeared"));
            }
            ensure!(expiry >= -1, "invalid expiration response");
            consume(key, data.bytes()?, (expiry >= 0).then_some(expiry as u64))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_errors_are_redacted_and_limits_apply() {
        for msg in [
            b"-ERR private-value\r\n".as_slice(),
            b"$999999999\r\n",
            b"*123456789\r\n",
            b"$4\r\nx\r\n",
            b":xxx\r\n",
        ] {
            let e = read_response(&mut &msg[..], &mut 100usize, 0)
                .err()
                .unwrap();
            assert!(!e.to_string().contains("private-value"));
        }
    }
    #[test]
    fn urls_do_not_accept_passwords_or_redis_db_paths() {
        for url in [
            "redis://x:y@host:123",
            "rediss://host:123/0",
            "tcp://x:1",
            "redis://x:0",
            "redis://x:1#test",
        ] {
            assert!(address(url).is_err());
        }
        assert_eq!(address("rediss://[::1]:6379").unwrap(), ("::1", 6379, true));
    }
}
