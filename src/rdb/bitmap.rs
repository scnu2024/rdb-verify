//! Redis native bitmaps carry a logical byte length and a Roaring64 portable
//! payload. Compare equivalent array, run and bitset containers identically.
//! Only one 16-bit container is normalized at a time, even for high offsets.
use super::Object;
use anyhow::{Context, Result, ensure};

struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(count)
            .context("short Roaring payload")?;
        self.0 = tail;
        Ok(head)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }
}

#[derive(Default)]
struct Runs {
    intervals: Vec<(u16, u16)>,
    cardinality: usize,
}
impl Runs {
    fn insert(&mut self, lo: u16, hi: u16) -> Result<()> {
        self.cardinality += usize::from(hi - lo) + 1;
        if let Some((_, end)) = self.intervals.last_mut() {
            ensure!(*end < lo, "Roaring values are unsorted or repeated");
            if end.checked_add(1) == Some(lo) {
                *end = hi;
                return Ok(());
            }
        }
        self.intervals.push((lo, hi));
        Ok(())
    }
    fn encode(self) -> Vec<u8> {
        // A long run costs four bytes, not one record per set bit.
        if self.intervals.len() <= 2048 {
            let mut encoded = Vec::with_capacity(1 + self.intervals.len() * 4);
            encoded.push(0);
            for (lo, hi) in self.intervals {
                encoded.extend(lo.to_le_bytes());
                encoded.extend(hi.to_le_bytes());
            }
            return encoded;
        }
        let mut bitmap = vec![0u8; 8193];
        bitmap[0] = 1;
        for (lo, hi) in self.intervals {
            for bit in lo..=hi {
                bitmap[1 + usize::from(bit / 8)] |= 1 << (bit % 8);
            }
        }
        bitmap
    }
}

fn parse(
    bytes: &[u8],
    length: u64,
    mut emit: impl FnMut(u64, Vec<u8>) -> Result<()>,
) -> Result<()> {
    ensure!(
        length <= i64::MAX as u64 / 8,
        "bitmap exceeds Redis logical length"
    );
    let mut c = Cursor(bytes);
    let buckets = c.u64()?;
    ensure!(
        buckets <= bytes.len() as u64 / 8,
        "bad Roaring bucket count"
    );
    let mut last_bucket = None;
    for _ in 0..buckets {
        let high = c.u32()?;
        ensure!(
            last_bucket.is_none_or(|p| p < high),
            "invalid Roaring bucket order"
        );
        last_bucket = Some(high);
        let start = c.0.len();
        let cookie = c.u32()?;
        let runs = cookie & 65535 == 12347;
        ensure!(runs || cookie == 12346, "invalid Roaring cookie");
        let n = if runs {
            (cookie >> 16) as usize + 1
        } else {
            c.u32()? as usize
        };
        ensure!((1..=65536).contains(&n), "invalid Roaring container count");
        let flags = if runs { c.take(n.div_ceil(8))? } else { &[] };
        let mut headers = Cursor(c.take(n * 4)?);
        let offsets = !runs || n >= 4;
        let mut index = Cursor(if offsets { c.take(n * 4)? } else { &[] });
        let mut last = None;
        for i in 0..n {
            let mid = headers.u16()?;
            ensure!(
                last.is_none_or(|p| p < mid),
                "invalid Roaring container order"
            );
            last = Some(mid);
            let base = (u64::from(high) << 32) | (u64::from(mid) << 16);
            let expected = usize::from(headers.u16()?) + 1;
            if offsets {
                ensure!(
                    index.u32()? as usize == start - c.0.len(),
                    "invalid Roaring offset"
                );
            }
            let mut data = Runs::default();
            if runs && flags[i / 8] & (1 << (i % 8)) != 0 {
                for _ in 0..c.u16()? {
                    let lo = c.u16()?;
                    let hi = lo
                        .checked_add(c.u16()?)
                        .context("Roaring run exceeds its container")?;
                    data.insert(lo, hi)?;
                }
            } else if expected <= 4096 {
                for _ in 0..expected {
                    let x = c.u16()?;
                    data.insert(x, x)?;
                }
            } else {
                for word in 0..1024u32 {
                    let mut v = c.u64()?;
                    while v != 0 {
                        let x = (word * 64 + v.trailing_zeros()) as u16;
                        data.insert(x, x)?;
                        v &= v - 1;
                    }
                }
            }
            ensure!(data.cardinality == expected, "Roaring cardinality mismatch");
            let max = data.intervals.last().context("empty Roaring container")?.1;
            ensure!(
                base + u64::from(max) < length * 8,
                "set bit outside bitmap length"
            );
            emit(base, data.encode())?;
        }
    }
    ensure!(c.0.is_empty(), "trailing Roaring bytes");
    Ok(())
}

pub(super) fn read(out: &mut Object<'_>, length: u64, bytes: &[u8]) -> Result<Vec<u8>> {
    parse(bytes, length, |base, data| {
        out.add(base.to_be_bytes().to_vec(), data, None)
    })?;
    Ok(length.to_be_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn payload(run: bool, n: u16) -> Vec<u8> {
        let mut b = 1u64.to_le_bytes().to_vec();
        b.extend(0u32.to_le_bytes());
        if run {
            b.extend(12347u32.to_le_bytes());
            b.push(1);
        } else {
            b.extend(12346u32.to_le_bytes());
            b.extend(1u32.to_le_bytes());
        }
        b.extend(0u16.to_le_bytes());
        b.extend((n - 1).to_le_bytes());
        if run {
            b.extend(1u16.to_le_bytes());
            b.extend(0u16.to_le_bytes());
            b.extend((n - 1).to_le_bytes());
        } else {
            b.extend(16u32.to_le_bytes());
            if n <= 4096 {
                for x in 0..n {
                    b.extend(x.to_le_bytes());
                }
            } else {
                let mut m = vec![0; 8192];
                for bit in 0..n {
                    m[usize::from(bit / 8)] |= 1 << (bit % 8);
                }
                b.extend(m);
            }
        }
        b
    }
    #[test]
    fn different_container_encodings_produce_same_runs() {
        for n in [1, 300, 4096, 4097, 63000] {
            let mut actual = Vec::new();
            for run in [true, false] {
                parse(&payload(run, n), 8192, |base, val| {
                    actual.push((base, val));
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(actual.len(), 2);
            assert_eq!(actual[0], actual[1]);
        }
    }
    #[test]
    fn rejects_bad_offsets_counts_out_of_range_and_truncated_values() {
        let b = payload(false, 200);
        let parse_it = |d: &[u8]| parse(d, 25, |_, _| Ok(()));
        for i in 0..b.len() {
            assert!(parse_it(&b[..i]).is_err());
        }
        for i in [0, 12, 16, 22, 24, 28] {
            let mut v = b.clone();
            v[i] ^= 1;
            assert!(parse_it(&v).is_err());
        }
        assert!(parse(&b, 24, |_, _| Ok(())).is_err());
        let mut v = b;
        v.push(0);
        assert!(parse_it(&v).is_err());
    }
}
