//! A single external sort interleaves the two snapshots. A key header sorts
//! before its children; equivalent components from both files are adjacent.
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use tempfile::{NamedTempFile, TempDir, TempPath};

const FAN_IN: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Kind {
    String,
    List,
    Set,
    Zset,
    Hash,
    Stream,
    Array,
    Opaque,
    Library,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::List => "list",
            Self::Set => "set",
            Self::Zset => "zset",
            Self::Hash => "hash",
            Self::Stream => "stream",
            Self::Array => "array",
            Self::Opaque => "opaque",
            Self::Library => "function_library",
        }
    }

    fn decode(tag: u8) -> Result<Self> {
        use Kind::*;
        [
            String, List, Set, Zset, Hash, Stream, Array, Opaque, Library,
        ]
        .get(tag as usize)
        .copied()
        .context("invalid run type")
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id {
    pub db: u64,
    pub key: Vec<u8>,
    pub part: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Row {
    pub id: Id,
    pub side: u8,
    pub kind: Kind,
    pub expiry: Option<u64>,
    pub no_evict: bool,
    pub value: Vec<u8>,
}

impl Row {
    fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.id.key.capacity()
            + self.value.capacity()
            + self.id.part.as_ref().map_or(0, Vec::capacity)
    }

    fn write(&self, w: &mut impl Write) -> Result<()> {
        w.write_all(&[self.kind as u8, self.side, self.no_evict as u8])?;
        w.write_all(&self.id.db.to_le_bytes())?;
        w.write_all(&self.expiry.unwrap_or(u64::MAX).to_le_bytes())?;
        for b in [Some(&self.id.key), self.id.part.as_ref(), Some(&self.value)] {
            let len = b.map_or(u64::MAX, |v| v.len() as u64);
            w.write_all(&len.to_le_bytes())?;
            if let Some(data) = b {
                w.write_all(data)?;
            }
        }
        Ok(())
    }

    fn read(r: &mut impl Read) -> Result<Option<Self>> {
        fn number(r: &mut impl Read) -> Result<u64> {
            let mut b = [0; 8];
            r.read_exact(&mut b)?;
            Ok(u64::from_le_bytes(b))
        }
        fn blob(r: &mut impl Read) -> Result<Option<Vec<u8>>> {
            let n = number(r)?;
            if n == u64::MAX {
                return Ok(None);
            }
            let mut buf = Vec::new();
            r.take(n).read_to_end(&mut buf)?;
            ensure!(buf.len() as u64 == n, "short sort record");
            Ok(Some(buf))
        }
        let mut h = [0; 3];
        r.read_exact(&mut h[..1])?;
        if h[0] == 255 {
            return Ok(None);
        }
        r.read_exact(&mut h[1..])?;
        let db = number(r)?;
        let expiry = number(r)?;
        let key = blob(r)?.context("missing run key")?;
        let part = blob(r)?;
        let value = blob(r)?.context("missing run value")?;
        Ok(Some(Self {
            id: Id { db, key, part },
            side: h[1],
            kind: Kind::decode(h[0])?,
            expiry: (expiry != u64::MAX).then_some(expiry),
            no_evict: h[2] != 0,
            value,
        }))
    }
}

struct Merge {
    inputs: Vec<BufReader<File>>,
    _paths: Vec<TempPath>,
    heap: BinaryHeap<Reverse<(Row, usize)>>,
}

impl Merge {
    fn open(paths: Vec<TempPath>) -> Result<Self> {
        let mut inputs = Vec::with_capacity(paths.len());
        let mut heap = BinaryHeap::new();
        for (i, path) in paths.iter().enumerate() {
            let mut reader = BufReader::new(File::open(path)?);
            let row = Row::read(&mut reader)?.context("empty sort run")?;
            heap.push(Reverse((row, i)));
            inputs.push(reader);
        }
        Ok(Self {
            inputs,
            _paths: paths,
            heap,
        })
    }
}

impl Iterator for Merge {
    type Item = Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        let Reverse((item, i)) = self.heap.pop()?;
        match Row::read(&mut self.inputs[i]) {
            Ok(Some(row)) => self.heap.push(Reverse((row, i))),
            Ok(None) => {}
            Err(e) => return Some(Err(e)),
        }
        Some(Ok(item))
    }
}

#[derive(Default, Debug, Serialize)]
pub struct SortStats {
    pub initial_runs: u64,
    pub intermediate_runs: u64,
    pub bytes_written: u64,
}

pub struct Sorter {
    chunk: Vec<Row>,
    bytes: usize,
    limit: usize,
    levels: Vec<Vec<TempPath>>,
    stats: SortStats,
    parent: Option<PathBuf>,
    dir: Option<TempDir>,
}

impl Sorter {
    pub fn new(limit: usize, parent: Option<PathBuf>) -> Self {
        Self {
            chunk: Vec::new(),
            bytes: 0,
            limit,
            levels: Vec::new(),
            stats: SortStats::default(),
            parent,
            dir: None,
        }
    }

    pub fn push(&mut self, row: Row) -> Result<()> {
        let size = row.bytes();
        if !self.chunk.is_empty() && self.bytes.saturating_add(size) > self.limit {
            self.flush()?;
        }
        self.bytes += size;
        self.chunk.push(row);
        Ok(())
    }

    fn directory(&mut self) -> Result<&Path> {
        if self.dir.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("rdb-verify-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            self.dir = Some(match &self.parent {
                Some(root) => builder.tempdir_in(root)?,
                None => builder.tempdir()?,
            });
        }
        Ok(self.dir.as_ref().context("missing sort directory")?.path())
    }

    fn run(&mut self, rows: impl Iterator<Item = Result<Row>>) -> Result<TempPath> {
        let mut file = NamedTempFile::new_in(self.directory()?)?;
        {
            let mut w = BufWriter::with_capacity(65536, file.as_file_mut());
            for row in rows {
                row?.write(&mut w)?;
            }
            w.write_all(&[255])?;
            w.flush()?;
        }
        self.stats.bytes_written += file.as_file().metadata()?.len();
        Ok(file.into_temp_path())
    }

    fn flush(&mut self) -> Result<()> {
        self.chunk.sort_unstable();
        let mut rows = std::mem::take(&mut self.chunk);
        self.bytes = 0;
        let mut path = self.run(rows.drain(..).map(Ok))?;
        // Reuse the backing allocation across successive runs.
        self.chunk = rows;
        self.stats.initial_runs += 1;
        // Compact full levels immediately, keeping the number of run paths
        // logarithmic even with a small sorting budget.
        let mut level = 0;
        loop {
            if self.levels.len() == level {
                self.levels.push(Vec::new());
            }
            self.levels[level].push(path);
            if self.levels[level].len() < FAN_IN {
                return Ok(());
            }
            let paths = std::mem::take(&mut self.levels[level]);
            path = self.run(Merge::open(paths)?)?;
            self.stats.intermediate_runs += 1;
            level += 1;
        }
    }

    pub fn finish(mut self, mut visit: impl FnMut(Row) -> Result<()>) -> Result<SortStats> {
        if self.levels.is_empty() {
            self.chunk.sort_unstable();
            for row in self.chunk {
                visit(row)?;
            }
        } else {
            if !self.chunk.is_empty() {
                self.flush()?;
            }
            let mut paths: Vec<_> = std::mem::take(&mut self.levels)
                .into_iter()
                .flatten()
                .collect();
            if paths.is_empty() {
                bail!("no sort runs");
            }
            while paths.len() > FAN_IN {
                let batch = paths.drain(..FAN_IN).collect();
                let path = self.run(Merge::open(batch)?)?;
                self.stats.intermediate_runs += 1;
                paths.push(path);
            }
            for row in Merge::open(paths)? {
                visit(row?)?;
            }
        }
        Ok(self.stats)
    }
}
