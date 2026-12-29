//! Bounded cursors for the compact encodings embedded in RDB strings.
use anyhow::{Context, Result, bail, ensure};

struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn get(&mut self, n: usize) -> Result<&'a [u8]> {
        let data = self.0.get(..n).context("truncated packed value")?;
        self.0 = &self.0[n..];
        Ok(data)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.get(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.get(2)?.try_into()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.get(4)?.try_into()?))
    }
    fn signed(&mut self, n: usize) -> Result<i64> {
        let mut buf = [0; 8];
        buf[..n].copy_from_slice(self.get(n)?);
        let shift = 64 - n * 8;
        Ok((i64::from_le_bytes(buf) << shift) >> shift)
    }
    fn number(&mut self, n: usize) -> Result<Vec<u8>> {
        Ok(self.signed(n)?.to_string().into_bytes())
    }

    fn listpack_entry(&mut self) -> Result<Vec<u8>> {
        let before = self.0.len();
        let tag = self.u8()?;
        let value = match tag {
            0..=127 => tag.to_string().into_bytes(),
            128..=191 => self.get((tag & 63) as usize)?.to_vec(),
            192..=223 => {
                let n = i16::from_be_bytes([tag & 31, self.u8()?]);
                ((n << 3) >> 3).to_string().into_bytes()
            }
            224..=239 => {
                let len = u16::from_be_bytes([tag & 15, self.u8()?]);
                self.get(len.into())?.to_vec()
            }
            240 => {
                let len = self.u32()?;
                self.get(len as usize)?.to_vec()
            }
            241 => self.number(2)?,
            242 => self.number(3)?,
            243 => self.number(4)?,
            244 => self.number(8)?,
            _ => bail!("unknown listpack entry"),
        };
        let len = before - self.0.len();
        let width = match len {
            0..=127 => 1,
            128..=16382 => 2,
            16383..=2097150 => 3,
            2097151..=268435454 => 4,
            _ => 5,
        };
        for i in 0..width {
            let bits = (len >> (7 * (width - 1 - i))) & 127;
            let expected = bits as u8 | if i == 0 { 0 } else { 128 };
            ensure!(self.u8()? == expected, "invalid listpack back length");
        }
        Ok(value)
    }

    fn ziplist_entry(&mut self, last: usize) -> Result<Vec<u8>> {
        let prev = match self.u8()? {
            254 => self.u32()? as usize,
            n => n.into(),
        };
        ensure!(last == prev, "invalid ziplist previous length");
        let tag = self.u8()?;
        match tag {
            0..=63 => Ok(self.get(tag.into())?.to_vec()),
            64..=127 => {
                let n = u16::from_be_bytes([tag & 63, self.u8()?]);
                Ok(self.get(n.into())?.to_vec())
            }
            128 => {
                let n = u32::from_be_bytes(self.get(4)?.try_into()?);
                Ok(self.get(n as usize)?.to_vec())
            }
            192 => self.number(2),
            208 => self.number(4),
            224 => self.number(8),
            240 => self.number(3),
            241..=253 => Ok((tag - 241).to_string().into_bytes()),
            254 => self.number(1),
            _ => bail!("unknown ziplist entry"),
        }
    }
}

pub struct Pack<'a> {
    input: Bytes<'a>,
    count: u16,
    seen: usize,
    size: usize,
    tail: Option<usize>,
    last_size: usize,
}

impl<'a> Pack<'a> {
    pub fn new(bytes: &'a [u8], zip: bool) -> Result<Self> {
        let mut input = Bytes(bytes);
        let size = input.u32()? as usize;
        ensure!(size == bytes.len(), "packed length mismatch");
        let tail = if zip {
            Some(input.u32()? as usize)
        } else {
            None
        };
        let count = input.u16()?;
        Ok(Self {
            input,
            count,
            seen: 0,
            size,
            tail,
            last_size: 0,
        })
    }
    pub fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let before = self.input.0.len();
        if self.input.0.first() == Some(&255) {
            ensure!(before == 1, "trailing packed data");
            ensure!(
                self.count == u16::MAX || self.count as usize == self.seen,
                "packed count mismatch"
            );
            if let Some(tail) = self.tail {
                ensure!(
                    tail == self.size - 1 - self.last_size,
                    "ziplist tail mismatch"
                );
            }
            return Ok(None);
        }
        let value = if self.tail.is_some() {
            self.input.ziplist_entry(self.last_size)?
        } else {
            self.input.listpack_entry()?
        };
        self.seen += 1;
        self.last_size = before - self.input.0.len();
        Ok(Some(value))
    }
    pub fn required(&mut self) -> Result<Vec<u8>> {
        self.next()?.context("incomplete packed entry")
    }
    pub fn int(&mut self) -> Result<i64> {
        std::str::from_utf8(&self.required()?)?
            .parse()
            .context("invalid packed number")
    }
    pub fn end(&mut self) -> Result<()> {
        ensure!(self.next()?.is_none(), "unexpected extra packed values");
        Ok(())
    }
}

pub fn intset(data: &[u8], mut emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
    let mut input = Bytes(data);
    let width = input.u32()? as usize;
    let n = input.u32()? as usize;
    ensure!(
        matches!(width, 2 | 4 | 8) && n.checked_mul(width) == Some(input.0.len()),
        "invalid intset size"
    );
    let mut prev = None;
    for _ in 0..n {
        let item = input.signed(width)?;
        ensure!(prev.is_none_or(|p| p < item), "unsorted intset");
        prev = Some(item);
        emit(item.to_string().into_bytes())?;
    }
    Ok(())
}

pub fn zipmap(data: &[u8], mut emit: impl FnMut(Vec<u8>, Vec<u8>) -> Result<()>) -> Result<()> {
    fn len(b: &mut Bytes<'_>) -> Result<usize> {
        match b.u8()? {
            254 => Ok(b.u32()? as usize),
            255 => bail!("missing zipmap entry"),
            n => Ok(n.into()),
        }
    }
    let mut input = Bytes(data);
    let expected = input.u8()?;
    let mut n = 0usize;
    while input.0.first() != Some(&255) {
        let k = len(&mut input)?;
        let field = input.get(k)?.to_vec();
        let v = len(&mut input)?;
        let free = input.u8()?;
        let value = input.get(v)?.to_vec();
        input.get(free.into())?;
        emit(field, value)?;
        n += 1;
    }
    ensure!(
        input.0.len() == 1 && (expected == 254 || expected as usize == n),
        "invalid zipmap trailer"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_negative_integer_and_bad_backref() {
        let mut b = [10, 0, 0, 0, 1, 0, 223, 253, 2, 255];
        let mut p = Pack::new(&b, false).unwrap();
        assert_eq!(p.int().unwrap(), -3);
        p.end().unwrap();
        b[8] = 1;
        assert!(Pack::new(&b, false).unwrap().next().is_err());
    }
    #[test]
    fn old_zipmap_padding() {
        zipmap(&[1, 1, b'f', 1, 1, b'v', 0, 255], |f, v| {
            assert_eq!(f, b"f");
            assert_eq!(v, b"v");
            Ok(())
        })
        .unwrap();
    }
}
