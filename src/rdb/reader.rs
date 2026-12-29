use anyhow::{Context, Result, bail, ensure};
use crc::{CRC_64_REDIS, Crc};
use std::io::{self, Read};

pub(super) const CRC: Crc<u64> = Crc::<u64>::new(&CRC_64_REDIS);

pub(super) struct Reader<R> {
    inner: R,
    digest: crc::Digest<'static, u64>,
    pub offset: u64,
    max: usize,
}

impl<R: Read> Read for Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if crate::interrupted() {
            return Err(io::Error::other("interrupted"));
        }
        let n = self.inner.read(buf)?;
        self.offset += n as u64;
        self.digest.update(&buf[..n]);
        Ok(n)
    }
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R, max: usize) -> Self {
        Self {
            inner,
            digest: CRC.digest(),
            offset: 0,
            max,
        }
    }

    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.read_exact(&mut b)?;
        Ok(b)
    }
    pub fn limit(&self) -> usize {
        self.max
    }
    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.fixed::<1>()?[0])
    }
    pub fn le64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.fixed()?))
    }
    pub fn len(&mut self) -> Result<u64> {
        let tag = self.byte()?;
        self.length(tag)
    }
    fn length(&mut self, tag: u8) -> Result<u64> {
        match tag {
            0..=63 => Ok(tag.into()),
            64..=127 => Ok(u16::from_be_bytes([tag & 63, self.byte()?]).into()),
            128 => Ok(u32::from_be_bytes(self.fixed()?).into()),
            129 => Ok(u64::from_be_bytes(self.fixed()?)),
            _ => bail!("invalid length prefix 0x{tag:02x}"),
        }
    }
    fn size(&self, n: u64) -> Result<usize> {
        ensure!(
            n <= self.max as u64,
            "blob of {n} bytes exceeds --max-blob-mib"
        );
        Ok(n as usize)
    }
    fn bytes(&mut self, n: u64) -> Result<Vec<u8>> {
        let size = self.size(n)?;
        let mut b = Vec::with_capacity(size.min(64 * 1024));
        self.take(n).read_to_end(&mut b)?;
        ensure!(b.len() == size, "truncated string");
        Ok(b)
    }
    pub fn string(&mut self) -> Result<Vec<u8>> {
        let tag = self.byte()?;
        match tag {
            192 => Ok((self.byte()? as i8).to_string().into_bytes()),
            193 => Ok(i16::from_le_bytes(self.fixed()?).to_string().into_bytes()),
            194 => Ok(i32::from_le_bytes(self.fixed()?).to_string().into_bytes()),
            195 => {
                let compressed = self.len()?;
                let size = self.len()?;
                let size = self.size(size)?;
                let b = self.bytes(compressed)?;
                lzf(&b, size)
            }
            _ => {
                let n = self.length(tag)?;
                self.bytes(n)
            }
        }
    }
    pub fn score(&mut self, binary: bool) -> Result<Vec<u8>> {
        if binary {
            return score(f64::from_le_bytes(self.fixed()?));
        }
        match self.byte()? {
            255 => score(f64::NEG_INFINITY),
            254 => score(f64::INFINITY),
            253 => bail!("NaN sorted-set score"),
            n => parse_score(&self.bytes(n.into())?),
        }
    }
    /// EOF is covered by the Redis checksum, the eight trailer bytes are not.
    pub fn finish(mut self, standalone: bool) -> Result<bool> {
        let mut trailer = [0; 8];
        self.inner
            .read_exact(&mut trailer)
            .context("truncated CRC64 trailer")?;
        let expected = u64::from_le_bytes(trailer);
        ensure!(
            expected == 0 || self.digest.finalize() == expected,
            "CRC64 mismatch"
        );
        ensure!(
            !standalone || self.inner.read(&mut [0])? == 0,
            "trailing data after RDB checksum"
        );
        Ok(expected != 0)
    }
}

pub(super) fn parse_score(bytes: &[u8]) -> Result<Vec<u8>> {
    score(
        std::str::from_utf8(bytes)?
            .parse::<f64>()
            .context("invalid sorted-set score")?,
    )
}

fn score(n: f64) -> Result<Vec<u8>> {
    ensure!(!n.is_nan(), "NaN sorted-set score");
    let normalized = if n == 0.0 { 0.0 } else { n };
    Ok(normalized.to_le_bytes().to_vec())
}

fn lzf(mut input: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(size.min(64 * 1024));
    let next = |src: &mut &[u8]| -> Result<usize> {
        let (&v, rest) = src.split_first().context("short LZF token")?;
        *src = rest;
        Ok(v.into())
    };
    while !input.is_empty() {
        let tag = next(&mut input)?;
        if tag < 32 {
            let count = tag + 1;
            ensure!(
                input.len() >= count && size - out.len() >= count,
                "invalid LZF literal"
            );
            out.extend_from_slice(&input[..count]);
            input = &input[count..];
        } else {
            let mut count = tag >> 5;
            if count == 7 {
                count += next(&mut input)?;
            }
            count += 2;
            let distance = ((tag & 31) << 8) + next(&mut input)? + 1;
            ensure!(
                distance <= out.len() && size - out.len() >= count,
                "invalid LZF back-reference"
            );
            // The source may overlap the destination.
            for _ in 0..count {
                out.push(out[out.len() - distance]);
            }
        }
    }
    ensure!(out.len() == size, "LZF length mismatch");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compression_checks_both_bounds() {
        assert_eq!(lzf(&[0, b'a', 64, 0], 5).unwrap(), b"aaaaa");
        for input in [
            &[0][..],
            &[64, 0],
            &[224],
            &[0, b'x', 64, 1],
            &[0, b'a', 64, 0],
        ] {
            assert!(lzf(input, 3).is_err());
        }
    }
    #[test]
    fn large_lengths_are_unsigned_and_limited() {
        let b = [129, 0, 0, 0, 1, 0, 0, 0, 0];
        assert_eq!(Reader::new(&b[..], 10).len().unwrap(), 1 << 32);
        assert!(Reader::new(&b[..], 10).string().is_err());
    }
}
