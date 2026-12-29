//! Decode Redis module *serialization* without loading third-party code.
//! Each primitive is tagged and length-delimited. LZF and integer string
//! encodings normalize through Reader::string. Floating point bits stay exact.
use super::{Inventory, Reader, redis_json};
use crate::Unsupported;
use crate::sort::{Id, Kind, Row, Sorter};
use anyhow::{Result, bail, ensure};
use std::io::Read;

fn label(mut id: u64, width: usize, alphabet: &[u8; 64]) -> String {
    let mut out = vec![' '; width];
    for ch in out.iter_mut().rev() {
        *ch = alphabet[(id & 63) as usize] as char;
        id >>= 6;
    }
    out.into_iter().collect()
}

fn type_name(id: u64) -> String {
    label(
        id >> 10,
        9,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
    )
}

fn data<R: Read>(r: &mut Reader<R>, mut out: Vec<u8>) -> Result<Vec<u8>> {
    loop {
        let op = r.len()?;
        if op == 0 {
            return Ok(out);
        }
        out.push(u8::try_from(op).map_err(|_| Unsupported("unknown module primitive".into()))?);
        match op {
            1 | 2 => out.extend(r.len()?.to_be_bytes()),
            3 => out.extend(r.fixed::<4>()?),
            4 => out.extend(r.fixed::<8>()?),
            5 => {
                let s = r.string()?;
                out.extend((s.len() as u64).to_be_bytes());
                ensure!(
                    s.len() <= r.limit().saturating_sub(out.len()),
                    "module exceeds blob limit"
                );
                out.extend(s);
            }
            _ => bail!(Unsupported("unknown module primitive".into())),
        }
        ensure!(out.len() <= r.limit(), "module exceeds blob limit");
    }
}

fn note(stats: &mut Inventory, id: u64) {
    let label = format!("{}@{}", type_name(id), id & 1023);
    *stats.module_types.entry(label).or_default() += 1;
}

pub(super) fn value<R: Read>(r: &mut Reader<R>, stats: &mut Inventory) -> Result<Vec<u8>> {
    let id = r.len()?;
    note(stats, id);
    let version = id & 1023;
    let encoded = data(r, id.to_be_bytes().to_vec())?;
    if type_name(id) == "ReJSON-RL" && matches!(version, 3 | 4) {
        ensure!(
            encoded.len() >= 17 && encoded[8] == 5,
            "invalid RedisJSON module framing"
        );
        let n = u64::from_be_bytes(encoded[9..17].try_into()?);
        ensure!(
            n == encoded.len() as u64 - 17,
            "extra RedisJSON module records"
        );
        if n <= redis_json::MAX_DOCUMENT as u64 {
            let mut value = (id & !1023).to_be_bytes().to_vec();
            value.push(255); // separate normalized values from wire primitives
            value.extend(redis_json::normalize(version, &encoded[17..])?);
            stats.redis_json_documents += 1;
            return Ok(value);
        }
    }
    stats.unknown("module");
    Ok(encoded)
}

pub(super) fn aux<R: Read>(
    r: &mut Reader<R>,
    stats: &mut Inventory,
    sink: &mut Sorter,
    side: u8,
) -> Result<()> {
    let id = r.len()?;
    ensure!(r.len()? == 2, "invalid module AUX phase type");
    let phase = match r.len()? {
        1 => "before",
        2 => "after",
        _ => bail!("invalid module AUX phase"),
    };
    note(stats, id);
    stats.unknown("module_aux");
    let key = format!("{}@{phase}", type_name(id)).into_bytes();
    sink.push(Row {
        id: Id {
            db: u64::MAX - 1,
            key,
            part: None,
            meta: false,
        },
        side,
        kind: Kind::ModuleAux,
        expiry: None,
        no_evict: false,
        value: data(r, id.to_be_bytes().to_vec())?,
    })
}

pub(super) fn metadata<R: Read>(
    r: &mut Reader<R>,
    stats: &mut Inventory,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let count = r.len()?;
    ensure!((1..=32).contains(&count), "invalid key metadata count");
    let mut result = vec![];
    let mut size = 0usize;
    for _ in 0..count {
        let spec = r.fixed::<4>()?;
        let id = u32::from_le_bytes(spec);
        let name = label(
            (id >> 8).into(),
            4,
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-",
        );
        let value = data(r, spec.to_vec())?;
        size = size.saturating_add(value.len());
        ensure!(size <= r.limit(), "key metadata exceeds blob limit");
        result.push((name.into_bytes(), value));
        stats.unknown("module_key_metadata");
    }
    Ok(result)
}
