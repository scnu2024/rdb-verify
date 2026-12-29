use anyhow::{Result, ensure};
use std::io::{BufRead, Read};

pub fn line(r: &mut impl BufRead, cap: usize) -> Result<Vec<u8>> {
    let mut buf = vec![];
    r.take(cap as u64 + 2).read_until(b'\n', &mut buf)?;
    ensure!(buf.ends_with(b"\r\n"), "expected bounded CRLF line");
    buf.truncate(buf.len() - 2);
    Ok(buf)
}

pub fn number(digits: &[u8]) -> Result<u64> {
    ensure!(
        !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        "expected unsigned decimal"
    );
    Ok(std::str::from_utf8(digits)?.parse()?)
}

pub fn bulk(r: &mut impl Read, n: usize) -> Result<Vec<u8>> {
    let mut s = Vec::with_capacity(n.min(65536));
    r.take(n as u64).read_to_end(&mut s)?;
    ensure!(s.len() == n, "truncated bulk string");
    crlf(r)?;
    Ok(s)
}

pub fn crlf(r: &mut impl Read) -> Result<()> {
    let mut b = [0; 2];
    r.read_exact(&mut b)?;
    ensure!(&b == b"\r\n", "missing CRLF after bulk string");
    Ok(())
}
