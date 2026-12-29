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
    Module,
    Library,
    ModuleAux,
    KeyMeta,
    Bitmap,
    Gcra,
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
            Self::Module => "module",
            Self::ModuleAux => "module_aux",
            Self::KeyMeta => "key_metadata",
            Self::Bitmap => "bitmap",
            Self::Gcra => "gcra",
            Self::Library => "function_library",
        }
    }

    fn decode(tag: u8) -> Result<Self> {
        use Kind::*;
        [
            String, List, Set, Zset, Hash, Stream, Array, Module, Library, ModuleAux, KeyMeta,
            Bitmap, Gcra,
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
    pub meta: bool,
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

    fn read(r: &mut impl Read, max: usize) -> Result<Option<Self>> {
        fn number(r: &mut impl Read) -> Result<u64> {
            let mut b = [0; 8];
            r.read_exact(&mut b)?;
            Ok(u64::from_le_bytes(b))
        }
        fn blob(r: &mut impl Read, max: usize) -> Result<Option<Vec<u8>>> {
            let n = number(r)?;
            if n == u64::MAX {
                return Ok(None);
            }
            ensure!(n <= max as u64, "oversized sort record");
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
        let key = blob(r, max)?.context("missing run key")?;
        let part = blob(r, max)?;
        let value = blob(r, max)?.context("missing run value")?;
        Ok(Some(Self {
            id: Id {
                db,
                key,
                part,
                meta: h[0] == Kind::KeyMeta as u8,
            },
            side: h[1],
            kind: Kind::decode(h[0])?,
            expiry: (expiry != u64::MAX).then_some(expiry),
            no_evict: h[2] != 0,
            value,
        }))
    }
}

// The expected digest stays in memory. Reject short, altered or extended
// runs before the report and staged events can be published.
struct Run {
    path: TempPath,
    expected: blake3::Hash,
    largest: usize,
}
struct Checked<T> {
    file: T,
    hash: blake3::Hasher,
    remaining: u64,
}
impl<T: Read> Read for Checked<T> {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(data)?;
        self.hash.update(&data[..n]);
        Ok(n)
    }
}
impl<T: Write> Write for Checked<T> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(std::io::Error::other(
                "sort write budget exceeded (--max-scratch-mib)",
            ));
        }
        let n = self.file.write(data)?;
        self.hash.update(&data[..n]);
        self.remaining -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

struct Merge {
    inputs: Vec<BufReader<Checked<File>>>,
    paths: Vec<Run>,
    heap: BinaryHeap<Reverse<(Row, usize)>>,
}

impl Merge {
    fn open(paths: Vec<Run>) -> Result<Self> {
        let mut inputs = Vec::with_capacity(paths.len());
        let mut heap = BinaryHeap::new();
        for (i, path) in paths.iter().enumerate() {
            let mut reader = BufReader::new(Checked {
                file: File::open(&path.path)?,
                hash: blake3::Hasher::new(),
                remaining: 0,
            });
            let row = Row::read(&mut reader, path.largest)?.context("empty sort run")?;
            heap.push(Reverse((row, i)));
            inputs.push(reader);
        }
        Ok(Self {
            inputs,
            paths,
            heap,
        })
    }
}

impl Iterator for Merge {
    type Item = Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        let Reverse((item, i)) = self.heap.pop()?;
        match Row::read(&mut self.inputs[i], self.paths[i].largest) {
            Ok(Some(row)) => self.heap.push(Reverse((row, i))),
            Ok(None) => match self.inputs[i].read(&mut [0]) {
                Ok(0) if self.inputs[i].get_ref().hash.finalize() == self.paths[i].expected => {}
                Err(e) => return Some(Err(e.into())),
                _ => return Some(Err(anyhow::anyhow!("sort run integrity failure"))),
            },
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
    scratch_limit: u64,
    levels: Vec<Vec<Run>>,
    stats: SortStats,
    parent: Option<PathBuf>,
    dir: Option<TempDir>,
}

impl Sorter {
    pub fn new(opts: &crate::Options) -> Self {
        Self {
            chunk: Vec::new(),
            bytes: 0,
            limit: opts.memory,
            scratch_limit: opts.max_scratch.unwrap_or(u64::MAX),
            levels: Vec::new(),
            stats: SortStats::default(),
            parent: opts.temp_dir.clone(),
            dir: None,
        }
    }

    pub fn push(&mut self, row: Row) -> Result<()> {
        crate::checkpoint()?;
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

    fn run(&mut self, rows: impl Iterator<Item = Result<Row>>) -> Result<Run> {
        let mut file = NamedTempFile::new_in(self.directory()?)?;
        let mut largest = 0;
        let mut checked = Checked {
            file: file.as_file_mut(),
            hash: blake3::Hasher::new(),
            remaining: self.scratch_limit - self.stats.bytes_written,
        };
        {
            let mut w = BufWriter::with_capacity(65536, &mut checked);
            for row in rows {
                crate::checkpoint()?;
                let item = row?;
                largest = largest.max(item.bytes());
                item.write(&mut w)?;
            }
            w.write_all(&[255])?;
            w.flush()?;
        }
        self.stats.bytes_written = self.scratch_limit - checked.remaining;
        let expected = checked.hash.finalize();
        Ok(Run {
            path: file.into_temp_path(),
            expected,
            largest,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_altered_temporary_run_never_yields_a_verdict() {
        let mut s = Sorter::new(&crate::Options::default());
        let row = Row {
            id: Id {
                db: 1,
                key: b"name".to_vec(),
                part: None,
                meta: false,
            },
            side: 0,
            kind: Kind::String,
            expiry: None,
            no_evict: false,
            value: b"value".to_vec(),
        };
        let run = s.run(std::iter::once(Ok(row))).unwrap();
        let mut contents = std::fs::read(&run.path).unwrap();
        let end = contents.len() - 2;
        contents[end] ^= 1;
        std::fs::write(&run.path, contents).unwrap();
        let mut m = Merge::open(vec![run]).unwrap();
        assert!(
            m.next()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("integrity")
        );
    }
}
