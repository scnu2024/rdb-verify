//! Inspect, never execute, Redis append-only files. Compare the RDB bases and
//! the ordered, framed command histories separately. No shell or server is used.
use crate::{
    Inventory, Options, Policy, Report, Unsupported, finish, input, rdb, sort::Sorter, wire,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Default, Serialize)]
pub struct Log {
    pub files: u64,
    pub bytes: u64,
    pub commands: u64,
    pub transactions: u64,
    pub timestamps: u64,
    pub restores: u64,
    pub has_rdb: bool,
    pub databases: BTreeSet<u32>,
}

#[derive(Debug, Serialize)]
pub struct Audit {
    pub format_version: u8,
    pub operation: &'static str,
    pub status: &'static str,
    pub exit_code: u8,
    pub source: Log,
    pub destination: Option<Log>,
    pub command_history_equal: Option<bool>,
    pub base: Option<Report>,
}

struct LogInput {
    log: Log,
    base: Inventory,
    hash: blake3::Hasher,
    db: u32,
    stamps: Vec<input::Stamp>,
}

struct Part {
    path: PathBuf,
    is_base: bool,
}

fn manifest(path: &Path, f: File) -> Result<Vec<Part>> {
    let mut parts = Vec::new();
    let mut base = None;
    let mut seen = BTreeSet::new();
    let mut prev = None;
    let mut buf = BufReader::new(f);
    while !buf.fill_buf()?.is_empty() {
        let mut line = vec![];
        buf.by_ref().take(4097).read_until(b'\n', &mut line)?;
        ensure!(
            line.len() <= 4096 && line.ends_with(b"\n"),
            "unterminated or oversized manifest line"
        );
        if line.starts_with(b"#") {
            continue;
        }
        let line = std::str::from_utf8(&line)?;
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        ensure!(
            fields.len() >= 6 && fields.len() % 2 == 0,
            "invalid manifest attributes"
        );
        let mut attrs = BTreeMap::new();
        for pair in fields.as_chunks::<2>().0 {
            let key = pair[0].to_ascii_lowercase();
            match key.as_str() {
                "file" | "type" => {}
                "seq" | "startoffset" | "endoffset" => {
                    wire::number(pair[1].as_bytes())?;
                }
                _ => bail!(Unsupported("unrecognized manifest attribute".into())),
            }
            ensure!(
                attrs.insert(key, pair[1]).is_none(),
                "duplicate manifest attribute"
            );
        }
        let filename = *attrs.get("file").context("manifest is missing file")?;
        ensure!(
            filename
                .bytes()
                .all(|x| x.is_ascii_alphanumeric() || b"._-".contains(&x))
                && matches!(
                    Path::new(filename)
                        .components()
                        .collect::<Vec<_>>()
                        .as_slice(),
                    [Component::Normal(_)]
                ),
            "expected a plain filename in the manifest"
        );
        ensure!(
            seen.insert(filename.to_ascii_lowercase()),
            "duplicate manifest filename"
        );
        let seq = wire::number(attrs.get("seq").context("missing sequence")?.as_bytes())?;
        ensure!(seq > 0, "zero manifest sequence");
        let file = path
            .parent()
            .context("missing manifest directory")?
            .join(filename);
        match *attrs.get("type").context("missing file type")? {
            "h" => continue,
            "b" => {
                ensure!(base.is_none(), "duplicate base");
                base = Some(Part {
                    path: file,
                    is_base: true,
                });
            }
            "i" => {
                ensure!(
                    prev.is_none_or(|s: u64| s.checked_add(1) == Some(seq)),
                    "nonconsecutive incremental files"
                );
                prev = Some(seq);
                parts.push(Part {
                    path: file,
                    is_base: false,
                });
            }
            _ => bail!(Unsupported("unknown manifest file type".into())),
        }
    }
    if let Some(first) = base {
        parts.insert(0, first);
    }
    ensure!(!parts.is_empty(), "no active AOF files");
    Ok(parts)
}

fn read_len(input: &mut impl BufRead, prefix: u8) -> Result<usize> {
    let s = wire::line(input, 22)?;
    ensure!(s.first() == Some(&prefix), "unexpected RESP type");
    Ok(usize::try_from(wire::number(&s[1..])?)?)
}

impl LogInput {
    fn read(path: &Path, side: u8, sink: &mut Sorter, cap: usize) -> Result<Self> {
        let mut result = Self {
            log: Log::default(),
            base: Inventory {
                checksum: "absent",
                ..Inventory::default()
            },
            hash: blake3::Hasher::new(),
            db: 0,
            stamps: vec![],
        };
        let (mut f, stamp) = input::open(path)?;
        let mut head = [0; 5];
        let n = f.read(&mut head)?;
        f.rewind()?;
        let is_manifest = path.extension().is_some_and(|v| v == "manifest")
            || head[..n].eq_ignore_ascii_case(b"file ");
        if is_manifest {
            ensure!(stamp.len() <= 8 * 1024 * 1024, "manifest exceeds 8 MiB");
            let parts = manifest(path, f)?;
            result.stamps.push(stamp);
            for (i, entry) in parts.iter().enumerate() {
                let (file, stamp) = input::open(&entry.path)
                    .with_context(|| format!("opening AOF segment {}", i + 1))?;
                result
                    .segment(file, stamp, entry.is_base, side, sink, cap)
                    .with_context(|| format!("AOF segment {}", i + 1))?;
            }
        } else {
            result.segment(f, stamp, true, side, sink, cap)?;
        }
        for stamp in &result.stamps {
            stamp.check()?;
        }
        ensure!(
            result.log.has_rdb || result.log.commands > 0,
            Unsupported("empty AOF has no verifiable records".into())
        );
        Ok(result)
    }

    fn segment(
        &mut self,
        f: File,
        stamp: input::Stamp,
        is_base: bool,
        side: u8,
        sink: &mut Sorter,
        cap: usize,
    ) -> Result<()> {
        let mut reader = BufReader::with_capacity(65536, f);
        self.log.files += 1;
        self.log.bytes += stamp.len();
        self.stamps.push(stamp);
        if reader.fill_buf()?.starts_with(b"REDIS") {
            ensure!(is_base, "RDB preamble inside an incremental segment");
            self.base = rdb::decode_stream(&mut reader, side, cap, sink, false)
                .context("AOF RDB preamble")?;
            self.log.has_rdb = true;
        }
        let mut committed = reader.stream_position()?;
        let mut tx = false;
        while !reader.fill_buf()?.is_empty() {
            crate::checkpoint()?;
            let at = reader.stream_position()?;
            let marker = reader.fill_buf()?[0];
            let result = if marker == b'#' {
                self.timestamp(&mut reader)
            } else {
                self.command(&mut reader, &mut tx, cap)
            };
            result.with_context(|| format!("AOF byte {at}, last complete boundary {committed}"))?;
            if !tx {
                committed = reader.stream_position()?;
            }
        }
        ensure!(!tx, "unfinished MULTI, last complete boundary {committed}");
        Ok(())
    }

    fn timestamp(&mut self, input: &mut impl BufRead) -> Result<()> {
        let line = wire::line(input, 64)?;
        let digits = line
            .strip_prefix(b"#TS:")
            .context("unknown AOF annotation")?;
        wire::number(digits)?;
        self.log.timestamps += 1;
        Ok(())
    }

    fn command(&mut self, input: &mut impl BufRead, tx: &mut bool, cap: usize) -> Result<()> {
        let argc = read_len(input, b'*')?;
        ensure!(
            (1..=1_048_576).contains(&argc),
            "invalid AOF argument count"
        );
        let len = read_len(input, b'$')?;
        ensure!((1..=1024).contains(&len), "invalid command length");
        let mut name = wire::bulk(input, len)?;
        ensure!(
            name.iter().all(u8::is_ascii_graphic),
            "invalid command name"
        );
        name.make_ascii_uppercase();
        self.hash.update(&(argc as u64).to_be_bytes());
        self.hash.update(&(len as u64).to_be_bytes());
        self.hash.update(&name);
        match &name[..] {
            b"MULTI" => {
                ensure!(!*tx && argc == 1, "invalid or nested MULTI");
                *tx = true;
            }
            b"EXEC" => {
                ensure!(*tx && argc == 1, "unmatched EXEC");
                *tx = false;
                self.log.transactions += 1;
            }
            b"SELECT" => ensure!(argc == 2, "bad SELECT arity"),
            b"RESTORE" | b"RESTORE-ASKING" => ensure!(argc >= 4, "bad RESTORE arity"),
            _ => {}
        }
        let mut function_restore = false;
        for idx in 1..argc {
            let n = read_len(input, b'$')?;
            ensure!(n <= cap, "AOF argument exceeds --max-blob-mib");
            self.hash.update(&(n as u64).to_be_bytes());
            if name == b"SELECT" || (idx == 1 && name == b"FUNCTION") {
                ensure!(n <= 128, "invalid selector");
                let value = wire::bulk(input, n)?;
                self.hash.update(&value);
                if name == b"SELECT" {
                    self.db = u32::try_from(wire::number(&value)?)?;
                    ensure!(self.db <= i32::MAX as u32, "invalid database index");
                } else if value.eq_ignore_ascii_case(b"RESTORE") {
                    ensure!(argc >= 3, "missing FUNCTION RESTORE payload");
                    function_restore = true;
                }
            } else if (idx == 3 && matches!(&name[..], b"RESTORE" | b"RESTORE-ASKING"))
                || (idx == 2 && function_restore)
            {
                let value = wire::bulk(input, n)?;
                rdb::validate_dump(&value)?;
                self.hash.update(&value);
                self.log.restores += 1;
            } else {
                let mut left = n;
                while left > 0 {
                    crate::checkpoint()?;
                    let data = input.fill_buf()?;
                    ensure!(!data.is_empty(), "truncated AOF argument");
                    let consumed = left.min(data.len());
                    self.hash.update(&data[..consumed]);
                    input.consume(consumed);
                    left -= consumed;
                }
                wire::crlf(input)?;
            }
        }
        self.log.commands += 1;
        self.log.databases.insert(self.db);
        Ok(())
    }
}

/// Validate framing and transactions, optionally comparing two histories.
/// Different histories can legitimately result in identical database state.
pub fn audit(path: &Path, other: Option<&Path>, opts: &Options) -> Result<Audit> {
    ensure!(
        opts.events.is_none(),
        "--events is unavailable for AOF history checks"
    );
    let mut sorter = Sorter::new(opts);
    let a = LogInput::read(path, 0, &mut sorter, opts.max_blob).context("source log")?;
    let b = other
        .map(|p| LogInput::read(p, 1, &mut sorter, opts.max_blob))
        .transpose()
        .context("destination log")?;
    let equal = b
        .as_ref()
        .map(|other| a.hash.finalize() == other.hash.finalize());
    let different_base = b.as_ref().is_some_and(|b| a.log.has_rdb != b.log.has_rdb);
    let has_base = a.log.has_rdb || b.as_ref().is_some_and(|b| b.log.has_rdb);
    let policy = if b.is_some() {
        Policy::Diff {
            as_of_ms: None,
            tolerance_ms: 0,
        }
    } else {
        Policy::Scan { target: None }
    };
    let mut stamps = a.stamps;
    let mut dst = None;
    let mut destination = None;
    if let Some(b) = b {
        stamps.extend(b.stamps);
        dst = Some(b.base);
        destination = Some(b.log);
    }
    for s in &stamps {
        s.check()?;
    }
    let base = if has_base {
        Some(finish(a.base, dst, policy, opts, sorter, &stamps)?)
    } else {
        None
    };
    let (status, exit_code) = if base.as_ref().is_some_and(|r| r.exit_code == 3) {
        ("incomplete", 3)
    } else if equal == Some(false)
        || different_base
        || base.as_ref().is_some_and(|r| r.exit_code == 1)
    {
        ("different_history", 1)
    } else if equal.is_some() {
        ("same_history", 0)
    } else {
        ("format_valid", 0)
    };
    Ok(Audit {
        format_version: 1,
        operation: "aof",
        source: a.log,
        destination,
        command_history_equal: equal,
        base,
        status,
        exit_code,
    })
}
