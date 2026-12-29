//! Redis wire-format decoder. Each container is flattened as it is read.
//! Encoding and iteration order are deliberately absent from logical identity.
mod bitmap;
mod modules;
mod packed;
mod reader;
mod redis_json;
mod stream;

use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::Unsupported;
use crate::sort::{Id, Kind, Row, Sorter};
use anyhow::{Context, Result, bail, ensure};
use packed::Pack;
use reader::{Reader, parse_score};
use serde::Serialize;

#[derive(Default, Debug, Serialize)]
pub struct Inventory {
    pub rdb_version: u16,
    pub redis_version: Option<String>,
    pub created_at_s: Option<u64>,
    pub checksum: &'static str,
    pub keys: u64,
    pub function_libraries: u64,
    pub by_db: BTreeMap<u64, u64>,
    pub by_type: BTreeMap<&'static str, u64>,
    pub expiring_keys: u64,
    #[serde(skip)]
    pub(crate) earliest: Option<u64>,
    pub hash_fields: u64,
    pub expiring_fields: u64,
    pub hashes_with_expiring_fields: u64,
    pub expiring_members: u64,
    pub sets_with_expiring_members: u64,
    pub redis_json_documents: u64,
    pub module_types: BTreeMap<String, u64>,
    pub module_aux_records: u64,
    pub metadata_classes: u64,
    pub module_comparison: &'static str,
    pub unsupported: BTreeMap<&'static str, u64>,
}

impl Inventory {
    pub(crate) fn policy(&mut self, serialized: bool) {
        self.module_aux_records = *self.unsupported.get("module_aux").unwrap_or(&0);
        self.metadata_classes = *self.unsupported.get("module_key_metadata").unwrap_or(&0);
        self.module_comparison = if serialized { "serialized" } else { "strict" };
        if serialized {
            for key in ["module", "module_aux", "module_key_metadata"] {
                self.unsupported.remove(key);
            }
        }
    }
    fn unknown(&mut self, what: &'static str) {
        *self.unsupported.entry(what).or_default() += 1;
    }
}

pub fn decode(
    path: &Path,
    side: u8,
    cap: usize,
    sink: &mut Sorter,
) -> Result<(Inventory, crate::input::Stamp)> {
    let (f, stamp) = crate::input::open(path)?;
    let mut file = BufReader::with_capacity(128 * 1024, f);
    let inv = decode_stream(&mut file, side, cap, sink, true)?;
    stamp.check()?;
    Ok((inv, stamp))
}

pub(crate) fn decode_stream<R: Read>(
    input: &mut R,
    side: u8,
    cap: usize,
    sink: &mut Sorter,
    standalone: bool,
) -> Result<Inventory> {
    let mut r = Reader::new(input, cap);
    let mut stats =
        process(&mut r, side, cap, sink).with_context(|| format!("at byte {}", r.offset))?;
    stats.checksum = if r.finish(standalone)? {
        "verified"
    } else {
        "disabled"
    };
    Ok(stats)
}

type Templates = BTreeMap<u64, Vec<Vec<u8>>>;

fn process<R: Read>(
    r: &mut Reader<R>,
    side: u8,
    cap: usize,
    sink: &mut Sorter,
) -> Result<Inventory> {
    ensure!(
        &r.fixed::<5>()? == b"REDIS",
        "expected a standalone REDIS snapshot"
    );
    let version = r.fixed::<4>()?;
    ensure!(version.iter().all(u8::is_ascii_digit), "bad RDB version");
    let version = std::str::from_utf8(&version)?.parse::<u16>()?;
    if !(5..=17).contains(&version) {
        bail!(Unsupported(format!("RDB version {version} outside 5..=17")));
    }
    let mut stats = Inventory {
        rdb_version: version,
        ..Default::default()
    };
    let mut templates = Templates::new();
    let mut template_bytes = 0usize;
    let mut db = 0;
    let mut metadata = Vec::new();
    let mut expiry = None;
    let (mut idle, mut freq, mut no_evict, mut meta) = (false, false, false, false);
    loop {
        let tag = r.byte()?;
        let pending = expiry.is_some() || idle || freq || no_evict || meta;
        if pending && matches!(tag, 242 | 244..=247 | 250 | 251 | 254 | 255) {
            bail!("orphaned key metadata");
        }
        match tag {
            255 => break,
            254 => {
                db = r.len()?;
                ensure!(db <= i32::MAX as u64, "invalid database index");
            }
            252 | 253 => {
                ensure!(expiry.is_none(), "duplicate expiration");
                let ms = if tag == 252 {
                    r.le64()?
                } else {
                    u32::from_le_bytes(r.fixed()?) as u64 * 1000
                };
                ensure!(ms <= i64::MAX as u64, "invalid key expiration");
                expiry = Some(ms);
            }
            251 => {
                r.len()?;
                r.len()?;
            }
            250 => {
                let name = r.string()?;
                let value = r.string()?;
                match name.as_slice() {
                    b"ctime" => stats.created_at_s = std::str::from_utf8(&value)?.parse().ok(),
                    b"redis-ver"
                        if value.len() < 64
                            && value.iter().all(|c| c.is_ascii_digit() || *c == b'.') =>
                    {
                        stats.redis_version = Some(String::from_utf8(value)?);
                    }
                    _ => {}
                }
            }
            249 => {
                ensure!(!freq, "duplicate frequency");
                freq = true;
                r.byte()?;
            }
            248 => {
                ensure!(!idle, "duplicate idle time");
                idle = true;
                r.len()?;
            }
            247 => modules::aux(r, &mut stats, sink, side)?,
            245 => library(r, &mut stats, sink, side)?,
            244 => {
                r.len()?;
                r.len()?;
                r.len()?;
            }
            243 => {
                ensure!(!meta, "duplicate module key metadata");
                meta = true;
                metadata = modules::metadata(r, &mut stats)?;
            }
            242 => {
                let tid = r.len()?;
                let mut names = Vec::new();
                for _ in 0..r.len()? {
                    let field = r.string()?;
                    template_bytes =
                        template_bytes.saturating_add(field.len() + size_of::<Vec<u8>>());
                    ensure!(
                        template_bytes <= cap,
                        "hash templates exceed --max-blob-mib"
                    );
                    names.push(field);
                }
                ensure!(
                    !names.is_empty() && templates.insert(tid, names).is_none(),
                    "invalid template record"
                );
            }
            241 => {
                ensure!(!no_evict, "duplicate no-evict flag");
                no_evict = true;
            }
            _ => {
                if !matches!(tag,0..=5|7|9..=36) {
                    bail!(Unsupported(format!(
                        "unsupported RDB type or opcode {tag} in database {db}"
                    )));
                }
                let key = r.string()?;
                Entry {
                    db,
                    key,
                    side,
                    tag,
                    expiry: expiry.take(),
                    no_evict,
                    metadata: std::mem::take(&mut metadata),
                }
                .consume(r, &mut stats, sink, &templates)?;
                (idle, freq, no_evict, meta) = (false, false, false, false);
            }
        }
    }
    Ok(stats)
}

fn library<R: Read>(
    r: &mut Reader<R>,
    stats: &mut Inventory,
    sink: &mut Sorter,
    side: u8,
) -> Result<()> {
    let code = r.string()?;
    // Function libraries are global, outside all legal database IDs.
    // Compare the set of exact serialized programs without executing
    // or logging them, even with name visibility enabled.
    if code.starts_with(b"#!") {
        stats.function_libraries += 1;
        sink.push(Row {
            id: Id {
                db: u64::MAX,
                meta: false,
                key: code,
                part: None,
            },
            side,
            kind: Kind::Library,
            expiry: None,
            no_evict: false,
            value: vec![],
        })?;
    } else {
        stats.unknown("function_library");
    }

    Ok(())
}

struct Entry {
    db: u64,
    key: Vec<u8>,
    side: u8,
    tag: u8,
    expiry: Option<u64>,
    no_evict: bool,
    metadata: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Entry {
    fn consume<R: Read>(
        self,
        r: &mut Reader<R>,
        stats: &mut Inventory,
        sink: &mut Sorter,
        templates: &Templates,
    ) -> Result<()> {
        let Self {
            db,
            key,
            side,
            tag,
            expiry,
            no_evict,
            metadata,
        } = self;
        let kind = match tag {
            0 => Kind::String,
            1 | 10 | 14 | 18 => Kind::List,
            2 | 11 | 20 | 34 | 35 => Kind::Set,
            3 | 5 | 12 | 17 => Kind::Zset,
            4 | 9 | 13 | 16 | 22..=25 | 30 | 32 => Kind::Hash,
            15 | 19 | 21 | 26 | 27 => Kind::Stream,
            28 => Kind::Array,
            7 => Kind::Module,
            29 if stats.rdb_version == 14 => Kind::Gcra,
            29 | 31 if stats.rdb_version >= 15 => Kind::Hash,
            33 if stats.rdb_version == 15 => Kind::Gcra,
            33 if stats.rdb_version >= 16 => Kind::Bitmap,
            36 if stats.rdb_version == 17 => Kind::Gcra,
            _ => bail!(Unsupported(format!(
                "unsupported RDB type or opcode {tag} in database {db}"
            ))),
        };

        let mut object = Object {
            db,
            side,
            key,
            kind,
            sink,
            count: 0,
            expiring: 0,
            earliest: expiry,
        };
        for (name, data) in metadata {
            object.sink.push(Row {
                id: Id {
                    db,
                    key: object.key.clone(),
                    part: Some(name),
                    meta: true,
                },
                side,
                kind: Kind::KeyMeta,
                value: data,
                expiry: None,
                no_evict: false,
            })?;
        }
        let value = if kind == Kind::Module {
            modules::value(r, stats)?
        } else if kind == Kind::Gcra {
            r.len()?.to_le_bytes().to_vec()
        } else {
            object
                .load(tag, r, templates)
                .with_context(|| format!("decoding {} (encoding {tag}, db {db})", kind.name()))?
        };
        if !matches!(
            kind,
            Kind::String | Kind::Module | Kind::Stream | Kind::Bitmap | Kind::Gcra
        ) {
            ensure!(object.count > 0, "empty container");
        }
        if kind == Kind::Hash {
            stats.hash_fields += object.count;
            stats.expiring_fields += object.expiring;
            stats.hashes_with_expiring_fields += u64::from(object.expiring > 0);
        }
        if kind == Kind::Set {
            stats.expiring_members += object.expiring;
            stats.sets_with_expiring_members += u64::from(object.expiring > 0);
        }
        if let Some(t) = object.earliest {
            stats.earliest = Some(stats.earliest.map_or(t, |old| old.min(t)));
        }
        stats.keys += 1;
        *stats.by_type.entry(kind.name()).or_default() += 1;
        *stats.by_db.entry(db).or_default() += 1;
        stats.expiring_keys += u64::from(expiry.is_some());
        object.sink.push(Row {
            id: Id {
                db,
                key: object.key,
                meta: false,
                part: None,
            },
            side,
            kind,
            value,
            expiry,
            no_evict,
        })?;

        Ok(())
    }
}

mod dump;
pub(crate) use dump::{DumpReader, validate_dump};

struct Object<'a> {
    db: u64,
    side: u8,
    key: Vec<u8>,
    kind: Kind,
    sink: &'a mut Sorter,
    count: u64,
    expiring: u64,
    earliest: Option<u64>,
}

impl Object<'_> {
    fn add(&mut self, part: Vec<u8>, value: Vec<u8>, expiry: Option<u64>) -> Result<()> {
        if let Some(ms) = expiry {
            ensure!(ms > 0 && ms < (1 << 48), "invalid subkey expiration");
            self.expiring += 1;
            self.earliest = Some(self.earliest.map_or(ms, |old| old.min(ms)));
        }
        self.count += 1;
        self.sink.push(Row {
            id: Id {
                db: self.db,
                key: self.key.clone(),
                meta: false,
                part: Some(part),
            },
            side: self.side,
            kind: self.kind,
            value,
            expiry,
            no_evict: false,
        })
    }
    fn item(&mut self, value: Vec<u8>) -> Result<()> {
        self.add(self.count.to_be_bytes().to_vec(), value, None)
    }
    fn packed(&mut self, tag: u8, bytes: &[u8]) -> Result<()> {
        let mut p = Pack::new(bytes, matches!(tag, 10 | 12 | 13 | 14))?;
        while let Some(first) = p.next()? {
            match tag {
                10 | 14 | 18 => self.item(first)?,
                12 | 17 => self.add(first, parse_score(&p.required()?)?, None)?,
                13 | 16 => self.add(first, p.required()?, None)?,
                20 => self.add(first, Vec::new(), None)?,
                23 | 25 | 34 => {
                    let value = if tag == 34 { Vec::new() } else { p.required()? };
                    // In a listpack the stored timestamp is already absolute.
                    // Its leading minimum is a scheduling hint, not a delta base.
                    let time = u64::try_from(p.int()?).context("negative packed deadline")?;
                    self.add(first, value, (time != 0).then_some(time))?;
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }
    fn load<R: Read>(
        &mut self,
        tag: u8,
        r: &mut Reader<R>,
        templates: &Templates,
    ) -> Result<Vec<u8>> {
        match tag {
            0 => return r.string(),
            1..=5 => {
                for _ in 0..r.len()? {
                    let x = r.string()?;
                    match tag {
                        1 => self.item(x)?,
                        2 => self.add(x, vec![], None)?,
                        3 | 5 => self.add(x, r.score(tag == 5)?, None)?,
                        4 => self.add(x, r.string()?, None)?,
                        _ => unreachable!(),
                    }
                }
            }
            9 => packed::zipmap(&r.string()?, |k, v| self.add(k, v, None))?,
            11 => packed::intset(&r.string()?, |k| self.add(k, vec![], None))?,
            10 | 12 | 13 | 16 | 17 | 20 | 23 | 25 | 34 => {
                if matches!(tag, 25 | 34) {
                    r.le64()?;
                }
                self.packed(tag, &r.string()?)?;
            }
            14 | 18 => {
                for _ in 0..r.len()? {
                    let container = if tag == 18 { r.len()? } else { 2 };
                    let blob = r.string()?;
                    match container {
                        1 => self.item(blob)?,
                        2 => self.packed(tag, &blob)?,
                        _ => bail!("invalid quicklist container"),
                    }
                }
            }
            15 | 19 | 21 | 26 | 27 => return stream::read(self, r, tag),
            22 | 24 | 35 => {
                let base = if tag == 22 { 1 } else { r.le64()? };
                for _ in 0..r.len()? {
                    let delta = r.len()?;
                    let expiry = if delta == 0 {
                        None
                    } else {
                        Some(base.checked_add(delta - 1).context("expiration overflow")?)
                    };
                    let part = r.string()?;
                    let value = if tag == 35 { Vec::new() } else { r.string()? };
                    self.add(part, value, expiry)?;
                }
            }
            28 => {
                let count = r.len()?;
                let index = match r.len()? {
                    0 => vec![],
                    1 => r.len()?.to_be_bytes().to_vec(),
                    _ => bail!("invalid array cursor"),
                };
                for _ in 0..count {
                    let pos = r.len()?;
                    ensure!(pos != u64::MAX, "invalid array index");
                    let (tag, data) = match r.len()? {
                        0 | 3 => (0, r.string()?),
                        n @ (1 | 2) => (n as u8, r.fixed::<8>()?.to_vec()),
                        _ => bail!("invalid array element type"),
                    };
                    let mut v = Vec::with_capacity(data.len() + 1);
                    v.push(tag);
                    v.extend(data);
                    self.add(pos.to_be_bytes().to_vec(), v, None)?;
                }
                return Ok(index);
            }
            30 => {
                let bytes = r.string()?;
                let mut p = Pack::new(&bytes, false)?;
                let id = u64::try_from(p.int()?)?;
                for f in templates.get(&id).context("unknown listpack template")? {
                    self.add(f.clone(), p.required()?, None)?;
                }
                p.end()?;
            }
            32 => {
                for f in templates.get(&r.len()?).context("unknown array template")? {
                    self.add(f.clone(), r.string()?, None)?;
                }
            }
            29 | 31 => {
                // Self-contained hash templates are used by DUMP, whereas
                // full snapshots refer to an earlier template definition.
                let mut names = Vec::new();
                let mut used = 0usize;
                let mut remember = |name: Vec<u8>, limit: usize| -> Result<()> {
                    used = used.saturating_add(name.len() + size_of::<Vec<u8>>());
                    ensure!(used <= limit, "template fields exceed blob limit");
                    names.push(name);
                    Ok(())
                };
                match r.len()? {
                    0 => {
                        let bytes = r.string()?;
                        let mut p = Pack::new(&bytes, false)?;
                        while let Some(f) = p.next()? {
                            remember(f, r.limit())?;
                        }
                    }
                    1 => {
                        for _ in 0..r.len()? {
                            remember(r.string()?, r.limit())?;
                        }
                    }
                    _ => bail!("bad self-contained template format"),
                }
                if tag == 29 {
                    let bytes = r.string()?;
                    let mut p = Pack::new(&bytes, false)?;
                    p.int()?;
                    for name in names {
                        self.add(name, p.required()?, None)?;
                    }
                    p.end()?;
                } else {
                    for name in names {
                        self.add(name, r.string()?, None)?;
                    }
                }
            }
            33 => return bitmap::read(self, r.len()?, &r.string()?),
            _ => unreachable!(),
        }
        Ok(Vec::new())
    }
}
