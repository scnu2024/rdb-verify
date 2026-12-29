//! DUMP and FUNCTION DUMP are self-contained object streams with a two-byte
//! version and CRC64 footer. They have no RDB file header, key name or TTL.
use super::{Entry, Inventory, Reader, Templates, library, modules, reader::CRC};
use crate::{Unsupported, sort::Sorter};
use anyhow::{Result, bail, ensure};

pub(crate) fn validate_dump(input: &[u8]) -> Result<(u16, &[u8])> {
    ensure!(input.len() >= 10, "truncated DUMP footer");
    let split = input.len() - 10;
    let version = u16::from_le_bytes(input[split..split + 2].try_into()?);
    let checksum = u64::from_le_bytes(input[split + 2..].try_into()?);
    ensure!(
        CRC.checksum(&input[..split + 2]) == checksum,
        "DUMP CRC64 mismatch"
    );
    if !(5..=17).contains(&version) {
        bail!(Unsupported(format!("unsupported DUMP version {version}")));
    }
    Ok((version, &input[..split]))
}

pub(crate) struct DumpReader<'a> {
    pub sink: &'a mut Sorter,
    pub side: u8,
    pub cap: usize,
    pub stats: Inventory,
}
impl DumpReader<'_> {
    fn validated<'a>(&mut self, data: &'a [u8]) -> Result<&'a [u8]> {
        let (version, body) = validate_dump(data)?;
        ensure!(
            self.stats.rdb_version == 0 || self.stats.rdb_version == version,
            "inconsistent DUMP versions"
        );
        self.stats.rdb_version = version;
        self.stats.checksum = "verified";
        Ok(body)
    }
    pub fn object(
        &mut self,
        db: u64,
        key: Vec<u8>,
        expiry: Option<u64>,
        data: &[u8],
    ) -> Result<()> {
        let body = self.validated(data)?;
        let mut r = Reader::new(body, self.cap);
        let mut tag = r.byte()?;
        let metadata = if tag == 243 {
            let parts = modules::metadata(&mut r, &mut self.stats)?;
            tag = r.byte()?;
            parts
        } else {
            Vec::new()
        };
        Entry {
            db,
            key,
            side: self.side,
            tag,
            expiry,
            no_evict: false,
            metadata,
        }
        .consume(&mut r, &mut self.stats, self.sink, &Templates::new())?;
        ensure!(r.offset == body.len() as u64, "trailing object bytes");
        Ok(())
    }
    pub fn functions(&mut self, data: &[u8]) -> Result<()> {
        let body = self.validated(data)?;
        let mut r = Reader::new(body, self.cap);
        while r.offset < body.len() as u64 {
            ensure!(r.byte()? == 245, "unrecognized function record");
            library(&mut r, &mut self.stats, self.sink, self.side)?;
        }
        Ok(())
    }
}
