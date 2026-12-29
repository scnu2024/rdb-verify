//! Binary-safe Redis snapshot verification, AOF history checks and guarded live comparisons.
//! See the CLI and README for supported types and exit codes.
#![forbid(unsafe_code)]

pub mod aof;
mod compare;
mod input;
pub mod live;
mod rdb;
mod sort;
mod wire;

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

static CANCELLED: AtomicBool = AtomicBool::new(false);
/// Install cooperative cancellation for this CLI process. Library callers do
/// not register a process-wide handler unless they explicitly call this.
pub fn install_signal_handler() -> Result<()> {
    ctrlc::set_handler(|| CANCELLED.store(true, Ordering::Relaxed))?;
    Ok(())
}
pub fn interrupted() -> bool {
    CANCELLED.load(Ordering::Relaxed)
}
fn checkpoint() -> Result<()> {
    ensure!(!interrupted(), "verification interrupted");
    Ok(())
}
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use tempfile::NamedTempFile;

pub use compare::{Finding, Summary};
pub use rdb::Inventory;
pub use sort::SortStats;

/// Limits are in bytes. The sort budget is a chunk target, not a process RSS cap.
pub struct Options {
    pub memory: usize,
    /// Cumulative temporary run write budget per comparison attempt, in bytes.
    pub max_scratch: Option<u64>,
    pub max_blob: usize,
    pub temp_dir: Option<PathBuf>,
    pub show_keys: bool,
    pub limit: usize,
    pub allow_unchecked: bool,
    /// Accept equality of typed persistence records for module data.
    pub serialized_modules: bool,
    pub events: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memory: 32 << 20,
            max_scratch: None,
            max_blob: 512 << 20,
            temp_dir: None,
            show_keys: false,
            limit: 30,
            allow_unchecked: false,
            serialized_modules: false,
            events: None,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Operation<'a> {
    /// Check field and member expiration features against an optional target (major, minor).
    Scan { target: Option<(u16, u16)> },
    /// Compare stored data. The optional cutoff only explains missing source records.
    Diff {
        after: &'a Path,
        as_of_ms: Option<u64>,
        tolerance_ms: u64,
    },
}

#[derive(Clone, Copy)]
enum Policy {
    Scan {
        target: Option<(u16, u16)>,
    },
    Diff {
        as_of_ms: Option<u64>,
        tolerance_ms: u64,
    },
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub format_version: u8,
    pub operation: &'static str,
    pub status: &'static str,
    pub exit_code: u8,
    pub source: Inventory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<Inventory>,
    pub target_redis: Option<String>,
    pub as_of_ms: Option<u64>,
    pub tolerance_ms: u64,
    pub summary: Summary,
    pub sort: SortStats,
    pub incomplete_reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<live::Evidence>,
}

#[derive(Debug)]
pub struct Unsupported(pub String);
impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unsupported {}

/// Decode, check integrity, sort, and compare. No output file is published on a
/// decoding or duplicate-identity error. Callers must inspect report.exit_code.
pub fn verify(before: &Path, op: Operation<'_>, opts: &Options) -> Result<Report> {
    ensure!(
        opts.memory > 0 && opts.max_blob > 0,
        "limits must be positive"
    );
    let mut sorter = sort::Sorter::new(opts);
    let (source, source_file) =
        rdb::decode(before, 0, opts.max_blob, &mut sorter).context("source")?;
    let mut inputs = vec![source_file];
    let (policy, destination) = match op {
        Operation::Scan { target } => (Policy::Scan { target }, None),
        Operation::Diff {
            after,
            as_of_ms,
            tolerance_ms,
        } => {
            let (dest, dest_file) =
                rdb::decode(after, 1, opts.max_blob, &mut sorter).context("destination")?;
            inputs.push(dest_file);
            (
                Policy::Diff {
                    as_of_ms,
                    tolerance_ms,
                },
                Some(dest),
            )
        }
    };
    finish(source, destination, policy, opts, sorter, &inputs)
}

fn finish(
    mut source: Inventory,
    mut destination: Option<Inventory>,
    op: Policy,
    opts: &Options,
    sorter: sort::Sorter,
    inputs: &[input::Stamp],
) -> Result<Report> {
    let (operation, target_redis, as_of_ms, tolerance_ms) = match op {
        Policy::Scan { target } => ("scan", target.map(|(a, b)| format!("{a}.{b}")), None, 0),
        Policy::Diff {
            as_of_ms,
            tolerance_ms,
        } => ("diff", None, as_of_ms, tolerance_ms),
    };
    source.policy(opts.serialized_modules);
    if let Some(d) = destination.as_mut() {
        d.policy(opts.serialized_modules);
    }
    let mut stage = if let Some(dest) = opts.events.as_deref() {
        ensure!(
            !dest.try_exists()?,
            "refusing to overwrite an existing events file"
        );
        let dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Some(NamedTempFile::new_in(dir).context("creating events file")?)
    } else {
        None
    };
    let mut incomplete_reasons = vec![];
    for (side, snapshot) in [
        ("source", Some(&source)),
        ("destination", destination.as_ref()),
    ] {
        if let Some(s) = snapshot {
            if s.checksum == "disabled" && !opts.allow_unchecked {
                incomplete_reasons.push(format!(
                    "{side}: checksum disabled (use --allow-unchecked to accept)"
                ));
            }
            for (name, n) in &s.unsupported {
                incomplete_reasons.push(format!("{side}: {n} unverified {name} record(s)"));
            }
        }
    }
    let (summary, sort) = {
        let mut events = stage.as_mut().map(BufWriter::new);
        let mut emit = |finding: &Finding| -> Result<()> {
            if let Some(out) = events.as_mut() {
                serde_json::to_writer(&mut *out, finding)?;
                out.write_all(b"\n")?;
            }
            Ok(())
        };
        let result = compare::compare(sorter, op, opts, &mut emit)?;
        if let Some(out) = events.as_mut() {
            out.flush()?;
        }
        result
    };
    for stamp in inputs {
        stamp.check()?;
    }
    checkpoint()?;
    if let (Some(stage), Some(path)) = (stage, opts.events.as_ref()) {
        stage.as_file().sync_all()?;
        checkpoint()?;
        stage
            .persist_noclobber(path)
            .context("saving new events file")?;
    }
    let (status, exit_code) = match (op, incomplete_reasons.is_empty(), summary.changes) {
        (_, false, _) => ("incomplete", 3),
        (Policy::Diff { .. }, true, 0) => ("match", 0),
        (Policy::Diff { .. }, true, _) => ("different", 1),
        (Policy::Scan { .. }, true, 0) => ("ok", 0),
        (Policy::Scan { .. }, true, _) => ("risk", 1),
    };
    Ok(Report {
        format_version: 1,
        operation,
        status,
        exit_code,
        source,
        destination,
        target_redis,
        as_of_ms,
        tolerance_ms,
        summary,
        sort,
        incomplete_reasons,
        live: None,
    })
}
