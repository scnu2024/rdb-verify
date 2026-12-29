//! Normalize Stream entries across listpack boundaries. Consumers and PELs
//! are separate records so a large group does not need to fit in a map.
use super::{Object, Pack, Reader};
use anyhow::{Result, ensure};
use std::io::Read;

fn append(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend((data.len() as u64).to_be_bytes());
    buf.extend(data);
}
fn part(kind: u8, components: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![kind];
    for c in components {
        append(&mut out, c);
    }
    out
}
fn numbers(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

#[derive(Default)]
struct Entries {
    live: u64,
    first: Option<[u64; 2]>,
    last: Option<[u64; 2]>,
}

impl Entries {
    fn node(&mut self, out: &mut Object<'_>, id: &[u8], bytes: &[u8]) -> Result<()> {
        ensure!(id.len() == 16, "invalid stream master ID");
        let base_ms = u64::from_be_bytes(id[..8].try_into()?);
        let base_seq = u64::from_be_bytes(id[8..].try_into()?);
        let mut lp = Pack::new(bytes, false)?;
        let live = u64::try_from(lp.int()?)?;
        let deleted = u64::try_from(lp.int()?)?;
        let fields = u64::try_from(lp.int()?)?;
        ensure!(
            fields > 0 && fields <= bytes.len() as u64,
            "invalid stream field count"
        );
        let mut master = vec![];
        for _ in 0..fields {
            master.push(lp.required()?);
        }
        ensure!(lp.int()? == 0, "bad stream header terminator");
        let start = self.live;
        for _ in 0..live + deleted {
            let flags = lp.int()?;
            ensure!((0..=3).contains(&flags), "unknown stream flags");
            // Sequence numbers restart when the millisecond counter advances.
            let id = [
                base_ms.wrapping_add_signed(lp.int()?),
                base_seq.wrapping_add_signed(lp.int()?),
            ];
            ensure!(
                self.last.is_none_or(|prev| id > prev),
                "unordered stream entries"
            );
            self.last = Some(id);
            let same = flags & 2 != 0;
            let n = if same {
                fields
            } else {
                u64::try_from(lp.int()?)?
            };
            ensure!(
                n > 0 && n <= bytes.len() as u64,
                "invalid stream entry width"
            );
            let mut row = Vec::new();
            for i in 0..n {
                if same {
                    append(&mut row, &master[i as usize]);
                } else {
                    append(&mut row, &lp.required()?);
                }
                append(&mut row, &lp.required()?);
            }
            let stride = if same { 3 + n } else { 4 + 2 * n };
            ensure!(
                u64::try_from(lp.int()?)? == stride,
                "invalid stream entry trailer"
            );
            if flags & 1 == 0 {
                self.live += 1;
                self.first.get_or_insert(id);
                let mut key = vec![0];
                key.extend(numbers(&id));
                out.add(key, row, None)?;
            }
        }
        ensure!(self.live - start == live, "stream node count mismatch");
        lp.end()
    }
}

pub(super) fn read<R: Read>(out: &mut Object<'_>, r: &mut Reader<R>, tag: u8) -> Result<Vec<u8>> {
    let mut entries = Entries::default();
    for _ in 0..r.len()? {
        entries.node(out, &r.string()?, &r.string()?)?;
    }
    let length = r.len()?;
    ensure!(length == entries.live, "stream length mismatch");
    let last = [r.len()?, r.len()?];
    ensure!(
        entries.last.is_none_or(|id| last >= id),
        "stream last ID precedes an entry"
    );
    let first = entries.first.unwrap_or([0, 0]);
    let mut meta = numbers(&last);
    if tag >= 19 {
        ensure!([r.len()?, r.len()?] == first, "stream first ID mismatch");
        let deleted = [r.len()?, r.len()?];
        let added = r.len()?;
        ensure!(added >= length, "stream entries-added below live count");
        meta.extend(numbers(&deleted));
        meta.extend(added.to_be_bytes());
    } else {
        meta.extend(numbers(&[0, 0, length]));
    }
    for _ in 0..r.len()? {
        let group = r.string()?;
        let mut state = numbers(&[r.len()?, r.len()?]);
        if tag >= 19 {
            state.extend(r.len()?.to_be_bytes());
        }
        out.add(part(1, &[&group]), state, None)?;
        for _ in 0..r.len()? {
            let id = r.fixed::<16>()?;
            out.add(
                part(2, &[&group, &id]),
                numbers(&[r.le64()?, r.len()?]),
                None,
            )?;
        }
        for _ in 0..r.len()? {
            let consumer = r.string()?;
            let seen = r.le64()?;
            let active = if tag >= 21 { r.le64()? } else { seen };
            out.add(
                part(3, &[&group, &consumer]),
                numbers(&[seen, active]),
                None,
            )?;
            for _ in 0..r.len()? {
                let id = r.fixed::<16>()?;
                out.add(part(4, &[&group, &id]), consumer.clone(), None)?;
            }
        }
        if tag >= 27 {
            for i in 0..r.len()? {
                out.add(
                    part(5, &[&group, &i.to_be_bytes()]),
                    r.fixed::<16>()?.to_vec(),
                    None,
                )?;
            }
        }
    }
    if tag >= 26 {
        meta.extend(numbers(&[r.len()?, r.len()?]));
        for _ in 0..r.len()? {
            let producer = r.string()?;
            for index in 0..r.len()? {
                let iid = r.string()?;
                out.add(
                    part(6, &[&producer, &iid]),
                    numbers(&[index, r.len()?, r.len()?]),
                    None,
                )?;
            }
        }
        meta.extend(numbers(&[r.len()?, r.len()?]));
    } else {
        meta.extend(numbers(&[100, 100, 0, 0]));
    }
    Ok(meta)
}
