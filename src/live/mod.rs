//! Conservative live comparison. A source read window brackets the destination
//! window. Drift invalidates the entire attempt before any events are published.
mod connection;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{
    Inventory, Options, Policy, Report, Unsupported, finish, rdb::DumpReader, sort::Sorter, wire,
};
use connection::Connection;

pub struct Endpoint {
    pub url: String,
    pub user: Option<String>,
    pub password_env: Option<String>,
}

pub struct Config {
    pub source: Endpoint,
    pub destination: Endpoint,
    pub db: Option<u32>,
    pub scan_count: u32,
    pub pipeline: usize,
    pub pause_ms: u64,
    pub timeout_ms: u64,
    pub max_seconds: u64,
    pub attempts: u32,
    pub retry_ms: u64,
    pub require_replica: bool,
    pub tolerance_ms: u64,
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub attempts: u32,
    pub selected_db: Option<u32>,
    pub replica_alignment_required: bool,
    pub source_offset: u64,
    pub destination_offset: u64,
    pub source_window_ms: [u64; 2],
    pub destination_window_ms: [u64; 2],
    pub scope: &'static str,
}

#[derive(Debug)]
struct Unstable(&'static str);
impl fmt::Display for Unstable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Unstable {}

#[derive(PartialEq)]
struct Guard {
    run: String,
    version: String,
    primary: bool,
    replication_id: String,
    offset: u64,
    counters: [u64; 6],
    databases: BTreeMap<u64, u64>,
}
struct Observation {
    guard: Guard,
    time_ms: u64,
}

fn pause(ms: u64, until: Instant) -> Result<()> {
    let end = Instant::now()
        .checked_add(Duration::from_millis(ms))
        .unwrap_or(until)
        .min(until);
    while Instant::now() < end {
        crate::checkpoint()?;
        std::thread::sleep(
            Duration::from_millis(50).min(end.saturating_duration_since(Instant::now())),
        );
    }
    crate::checkpoint()
}

fn observe(c: &mut Connection) -> Result<Observation> {
    let text = c
        .command(&[
            b"INFO",
            b"server",
            b"persistence",
            b"replication",
            b"stats",
            b"keyspace",
        ])?
        .bytes()?;
    let info = std::str::from_utf8(&text).context("invalid Redis INFO")?;
    let mut fields = BTreeMap::new();
    let mut databases = BTreeMap::new();
    for line in info.lines() {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        if let Some(id) = name
            .strip_prefix("db")
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            let keys = val
                .split(',')
                .find_map(|x| x.strip_prefix("keys="))
                .context("missing database size")?;
            databases.insert(id.parse::<u32>()? as u64, keys.parse()?);
        } else {
            fields.insert(name, val);
        }
    }
    let get = |name: &str| {
        fields
            .get(name)
            .copied()
            .with_context(|| format!("missing INFO field {name}"))
    };
    let num = |name: &str| -> Result<u64> { Ok(get(name)?.parse()?) };
    let version = get("redis_version")?;
    let major = version
        .split('.')
        .next()
        .context("missing Redis version")?
        .parse::<u32>()?;
    ensure!(
        major >= 7,
        Unsupported("live mode requires Redis 7 or newer".into())
    );
    ensure!(
        get("redis_mode")? == "standalone",
        Unsupported("live mode requires a standalone Redis endpoint, not a cluster node".into())
    );
    ensure!(
        num("loading")? == 0 && fields.get("async_loading").is_none_or(|s| *s == "0"),
        Unstable("server is loading data")
    );
    let primary = match get("role")? {
        "master" => true,
        "slave" | "replica" => {
            ensure!(
                get("master_link_status")? == "up" && num("master_sync_in_progress")? == 0,
                Unstable("replica unavailable or synchronizing")
            );
            false
        }
        _ => bail!(Unsupported("unexpected Redis role".into())),
    };
    let offset = num(if primary {
        "master_repl_offset"
    } else {
        "slave_repl_offset"
    })?;
    let counters = [
        num("rdb_changes_since_last_save")?,
        num("rdb_saves")?,
        num("rdb_last_save_time")?,
        num("expired_keys")?,
        num("evicted_keys")?,
        fields
            .get("expired_subkeys")
            .map(|v| v.parse())
            .transpose()?
            .unwrap_or(0),
    ];
    let run = get("run_id")?.to_owned();
    let replication_id = get("master_replid")?.to_owned();
    ensure!(
        !run.is_empty() && !replication_id.is_empty(),
        "missing server identity"
    );
    Ok(Observation {
        guard: Guard {
            run,
            primary,
            replication_id,
            offset,
            counters,
            databases,
            version: version.to_owned(),
        },
        time_ms: num("server_time_usec")? / 1000,
    })
}

fn capture(
    c: &mut Connection,
    g: &Guard,
    side: u8,
    sink: &mut Sorter,
    cfg: &Config,
    cap: usize,
    until: Instant,
) -> Result<Inventory> {
    let mut decoder = DumpReader {
        side,
        sink,
        cap,
        stats: Inventory {
            redis_version: Some(g.version.clone()),
            ..Default::default()
        },
    };
    decoder.functions(&c.command(&[b"FUNCTION", b"DUMP"])?.bytes()?)?;
    let selected = match cfg.db {
        Some(n) => vec![n as u64],
        None => g.databases.keys().copied().collect(),
    };
    let count = cfg.scan_count.to_string();
    for db in selected {
        let expect = g.databases.get(&db).copied().unwrap_or(0);
        c.expect_ok(&[b"SELECT", db.to_string().as_bytes()])?;
        let mut cursor = 0u64;
        let mut seen = 0u64;
        loop {
            ensure!(Instant::now() < until, "live capture deadline exceeded");
            let mut page = c
                .command(&[
                    b"SCAN",
                    cursor.to_string().as_bytes(),
                    b"COUNT",
                    count.as_bytes(),
                ])?
                .array()?;
            ensure!(page.len() == 2, "invalid SCAN response");
            let keys = page
                .pop()
                .unwrap()
                .array()?
                .into_iter()
                .map(|v| v.bytes())
                .collect::<Result<Vec<_>>>()?;
            let next = wire::number(&page.pop().unwrap().bytes()?)?;
            ensure!(
                cursor == 0 || cursor != next,
                Unstable("repeated SCAN cursor")
            );
            cursor = next;
            seen = seen
                .checked_add(keys.len() as u64)
                .context("key count overflow")?;
            ensure!(
                seen <= expect,
                Unstable("key count increased or SCAN repeated a key")
            );
            for batch in keys.chunks(cfg.pipeline) {
                c.objects(batch, |key, body, expiry| {
                    decoder.object(db, key.to_vec(), expiry, &body)
                })?;
            }
            if cursor == 0 {
                break;
            }
            if cfg.pause_ms > 0 {
                pause(cfg.pause_ms, until)?;
            }
        }
        ensure!(
            seen == expect && c.command(&[b"DBSIZE"])?.int()? == i64::try_from(expect)?,
            Unstable("key count changed or the scan was incomplete")
        );
    }
    Ok(decoder.stats)
}

fn check_window(before: &Observation, after: &Observation, inv: &Inventory) -> Result<()> {
    ensure!(
        before.guard == after.guard && after.time_ms >= before.time_ms,
        Unstable(
            "server identity, writes, expiry counters, role or replication state changed during capture"
        )
    );
    ensure!(
        inv.earliest.is_none_or(|ms| ms > after.time_ms),
        Unstable("a key or subkey reached its deadline during capture")
    );
    Ok(())
}

fn align(a: &Guard, b: &Guard, require: bool) -> Result<()> {
    ensure!(
        a.run != b.run,
        Unsupported("both endpoints identify the same Redis process".into())
    );
    if require {
        ensure!(
            a.primary && !b.primary,
            Unsupported("expected a primary followed by its replica".into())
        );
        ensure!(
            a.replication_id == b.replication_id && a.offset == b.offset,
            Unstable("replica lineage or offset does not match the primary")
        );
    }
    Ok(())
}

fn attempt(cfg: &Config, options: &Options, until: Instant, number: u32) -> Result<Report> {
    let mut a = Connection::connect(&cfg.source, cfg, until, options.max_blob)
        .context("connecting to source")?;
    let mut b = Connection::connect(&cfg.destination, cfg, until, options.max_blob)
        .context("connecting to destination")?;
    let first = observe(&mut a).context("source preflight")?;
    let second = observe(&mut b).context("destination preflight")?;
    align(&first.guard, &second.guard, cfg.require_replica)?;
    let mut sorter = Sorter::new(options);
    let left = capture(
        &mut a,
        &first.guard,
        0,
        &mut sorter,
        cfg,
        options.max_blob,
        until,
    )
    .context("source capture")?;
    let right = capture(
        &mut b,
        &second.guard,
        1,
        &mut sorter,
        cfg,
        options.max_blob,
        until,
    )
    .context("destination capture")?;
    let end_b = observe(&mut b).context("destination final check")?;
    let end_a = observe(&mut a).context("source final check")?;
    ensure!(Instant::now() <= until, "live capture deadline exceeded");
    check_window(&second, &end_b, &right)?;
    check_window(&first, &end_a, &left)?;
    align(&end_a.guard, &end_b.guard, cfg.require_replica)?;
    drop((a, b));
    let policy = Policy::Diff {
        as_of_ms: None,
        tolerance_ms: cfg.tolerance_ms,
    };
    let mut report = finish(left, Some(right), policy, options, sorter, &[])?;
    report.operation = "live";
    report.live = Some(Evidence {
        attempts: number,
        selected_db: cfg.db,
        replica_alignment_required: cfg.require_replica,
        source_offset: first.guard.offset,
        destination_offset: second.guard.offset,
        source_window_ms: [first.time_ms, end_a.time_ms],
        destination_window_ms: [second.time_ms, end_b.time_ms],
        scope: "selected keyspace, absolute expirations and function libraries",
    });
    Ok(report)
}

/// Verify overlapping, stable observation windows. An inconclusive attempt
/// discards the sorter and retries from cursor zero, never reusing rows.
pub fn verify(cfg: &Config, options: &Options) -> Result<Report> {
    ensure!(
        (1..=64).contains(&cfg.pipeline) && (1..=10000).contains(&cfg.scan_count),
        "invalid pipeline or scan count"
    );
    ensure!(
        (1..=100).contains(&cfg.attempts) && cfg.timeout_ms > 0 && cfg.max_seconds > 0,
        "invalid retry or timeout limits"
    );
    ensure!(
        options.memory > 0 && options.max_blob > 0,
        "limits must be positive"
    );
    let until = Instant::now()
        .checked_add(Duration::from_secs(cfg.max_seconds))
        .context("capture deadline out of range")?;
    for i in 1..=cfg.attempts {
        match attempt(cfg, options, until, i) {
            Err(e) if e.is::<Unstable>() => {
                if i == cfg.attempts || Instant::now() >= until {
                    bail!(Unsupported(format!(
                        "no stable observation window in {i} attempt(s): {e:#}"
                    )));
                }
                pause(cfg.retry_ms, until)?;
            }
            result => return result,
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> Observation {
        Observation {
            guard: Guard {
                run: "a".into(),
                version: "7.4.12".into(),
                primary: true,
                replication_id: "history".into(),
                offset: 90,
                counters: [0; 6],
                databases: BTreeMap::new(),
            },
            time_ms: 100,
        }
    }

    #[test]
    fn drift_and_counter_resets_make_the_window_inconclusive() {
        let initial = endpoint();
        let empty = Inventory::default();
        let mut next = endpoint();
        next.time_ms += 2;
        check_window(&initial, &next, &empty).unwrap();
        next.guard.run = "other".into();
        assert!(check_window(&initial, &next, &empty).is_err());
        next = endpoint();
        next.guard.counters[0] = 1;
        assert!(check_window(&initial, &next, &empty).is_err());
        assert!(check_window(&next, &initial, &empty).is_err());
        next = endpoint();
        next.guard.offset += 1;
        assert!(check_window(&initial, &next, &empty).is_err());
    }

    #[test]
    fn clock_reversal_and_reached_deadlines_are_rejected() {
        let initial = endpoint();
        let mut next = endpoint();
        next.time_ms -= 1;
        assert!(check_window(&initial, &next, &Inventory::default()).is_err());
        next.time_ms = 105;
        let mut inv = Inventory {
            earliest: Some(105),
            ..Default::default()
        };
        assert!(check_window(&initial, &next, &inv).is_err());
        inv.earliest = Some(106);
        check_window(&initial, &next, &inv).unwrap();
    }

    #[test]
    fn replica_mode_needs_a_shared_lineage_and_offset() {
        let source = endpoint().guard;
        let mut replica = endpoint().guard;
        replica.primary = false;
        replica.run = "b".into();
        align(&source, &replica, true).unwrap();
        replica.offset -= 1;
        assert!(align(&source, &replica, true).is_err());
        replica.offset = source.offset;
        replica.replication_id = "new".into();
        assert!(align(&source, &replica, true).is_err());
        align(&source, &replica, false).unwrap();
    }
}
