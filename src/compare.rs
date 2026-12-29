use crate::sort::{Id, Kind, Row, SortStats, Sorter};
use crate::{Options, Policy};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct Finding {
    pub code: String,
    pub severity: &'static str,
    pub db: Option<u64>,
    pub key: String,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    pub before_ms: Option<u64>,
    pub after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_kind: Option<Kind>,
}

#[derive(Default, Debug, Serialize)]
pub struct Summary {
    pub changes: u64,
    pub notices: u64,
    pub tolerated_deadlines: u64,
    pub counts: BTreeMap<String, u64>,
    pub examples: Vec<Finding>,
    pub omitted: u64,
}

fn name(bytes: &[u8], visible: bool) -> String {
    if !visible {
        return format!("id:{}", &blake3::hash(bytes).to_hex()[..32]);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return format!("text:{text}");
    }
    let mut out = String::from("hex:");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn part_name(kind: Kind, part: &[u8], visible: bool) -> String {
    if kind == Kind::Bitmap
        && let Ok(bytes) = part.try_into()
    {
        return format!("bit_base:{}", u64::from_be_bytes(bytes));
    }
    if matches!(kind, Kind::List | Kind::Array)
        && let Ok(bytes) = part.try_into()
    {
        return format!("index:{}", u64::from_be_bytes(bytes));
    }
    if kind == Kind::Stream && part.len() == 17 && part[0] == 0 && visible {
        let ms = u64::from_be_bytes(part[1..9].try_into().unwrap());
        let seq = u64::from_be_bytes(part[9..].try_into().unwrap());
        return format!("entry:{ms}-{seq}");
    }
    name(part, visible)
}

fn unit(row: &Row) -> &'static str {
    if row.kind == Kind::ModuleAux {
        return "module_aux";
    }
    if row.kind == Kind::KeyMeta {
        return "key_metadata";
    }
    if row.kind == Kind::Bitmap && row.id.part.is_some() {
        return "bitmap_block";
    }
    if row.kind == Kind::Library {
        return "library";
    }
    if row.id.part.is_none() {
        return "key";
    }
    match row.kind {
        Kind::Hash => "field",
        Kind::Set | Kind::Zset => "member",
        Kind::Stream if row.id.part.as_ref().is_some_and(|p| p.first() == Some(&0)) => {
            "stream_entry"
        }
        Kind::Stream => "stream_state",
        _ => "element",
    }
}

struct Missing {
    row: Row,
    // If every member of a missing hash/set had an expiry, the last one
    // may explain the disappearance of the whole container.
    all_expire: bool,
    max_expiry: Option<u64>,
}

struct Audit<'a> {
    options: &'a Options,
    op: Policy,
    emit: &'a mut dyn FnMut(&Finding) -> Result<()>,
    summary: Summary,
    common: bool,
    missing: Option<Missing>,
}

impl Audit<'_> {
    fn record(
        &mut self,
        row: &Row,
        code: &str,
        change: bool,
        before: Option<u64>,
        after: Option<u64>,
        new_kind: Option<Kind>,
    ) -> Result<()> {
        let s = &mut self.summary;
        if change {
            s.changes += 1;
        } else {
            s.notices += 1;
        }
        *s.counts.entry(code.to_owned()).or_default() += 1;
        let preview = s.examples.len() < self.options.limit;
        if !preview {
            s.omitted += 1;
        }
        if !preview && self.options.events.is_none() {
            return Ok(());
        }
        let visible = self.options.show_keys;
        let event = Finding {
            code: code.to_owned(),
            severity: if change { "change" } else { "info" },
            db: (!matches!(row.kind, Kind::Library | Kind::ModuleAux)).then_some(row.id.db),
            key: name(&row.id.key, visible && row.kind != Kind::Library),
            kind: row.kind,
            part: row
                .id
                .part
                .as_ref()
                .map(|p| part_name(row.kind, p, visible)),
            before_ms: before,
            after_ms: after,
            delta_ms: before
                .zip(after)
                .filter(|(x, y)| x != y)
                .map(|(x, y)| y as i64 - x as i64),
            new_kind,
        };
        (self.emit)(&event)?;
        if preview {
            s.examples.push(event);
        }
        Ok(())
    }

    fn scan(&mut self, row: &Row, target: Option<(u16, u16)>) -> Result<()> {
        if row.id.part.is_none() || row.expiry.is_none() {
            return Ok(());
        }
        let required = if row.kind == Kind::Hash {
            (7, 4)
        } else {
            (8, 12)
        };
        let risk = target.is_some_and(|v| v < required);
        let code = if risk {
            format!("{}_ttl_unsupported", unit(row))
        } else {
            format!("{}_ttl_present", unit(row))
        };
        self.record(row, &code, risk, row.expiry, None, None)
    }

    fn compare_pair(&mut self, a: &Row, b: &Row, tolerance: u64) -> Result<()> {
        if a.kind != b.kind {
            self.record(a, "type_changed", true, a.expiry, b.expiry, Some(b.kind))?;
        } else if a.value != b.value {
            let code = match (a.kind, a.id.part.is_some()) {
                (Kind::Module, _) => "module_payload_changed".to_string(),
                (Kind::ModuleAux, _) => "module_aux_changed".to_string(),
                (Kind::KeyMeta, _) => "key_metadata_changed".to_string(),
                (Kind::Bitmap, false) => "bitmap_length_changed".to_string(),
                (Kind::Bitmap, true) => "bitmap_block_changed".to_string(),
                (Kind::Zset, true) => "score_changed".to_string(),
                (Kind::Stream, false) => "stream_metadata_changed".to_string(),
                (Kind::Array, false) => "array_cursor_changed".to_string(),
                _ => format!("{}_value_changed", unit(a)),
            };
            self.record(a, &code, true, a.expiry, b.expiry, None)?;
        }
        if a.no_evict != b.no_evict {
            self.record(
                a,
                if b.no_evict {
                    "no_evict_added"
                } else {
                    "no_evict_removed"
                },
                true,
                a.expiry,
                b.expiry,
                None,
            )?;
        }
        let reason = match (a.expiry, b.expiry) {
            (x, y) if x == y => return Ok(()),
            (Some(_), None) => "removed",
            (None, Some(_)) => "added",
            (Some(x), Some(y)) if x.abs_diff(y) <= tolerance => {
                self.summary.tolerated_deadlines += 1;
                return Ok(());
            }
            (Some(x), Some(y)) if y > x => "later",
            (Some(_), Some(_)) => "earlier",
            (None, None) => return Ok(()),
        };
        self.record(
            a,
            &format!("{}_ttl_{reason}", unit(a)),
            true,
            a.expiry,
            b.expiry,
            None,
        )
    }

    fn absent(&mut self, row: &Row, expires: Option<u64>, derived: bool) -> Result<()> {
        let cutoff = match self.op {
            Policy::Diff { as_of_ms, .. } => as_of_ms,
            _ => None,
        };
        let elapsed = matches!((cutoff,expires),(Some(t),Some(e)) if e<=t);
        let suffix = if elapsed && derived {
            "all_members_elapsed"
        } else if elapsed {
            "elapsed"
        } else if expires.is_some() && cutoff.is_none() {
            "missing_expiry_uncertain"
        } else {
            "missing"
        };
        self.record(
            row,
            &format!("{}_{suffix}", unit(row)),
            !elapsed,
            expires,
            None,
            None,
        )
    }
    fn finish_key(&mut self) -> Result<()> {
        if let Some(m) = self.missing.take() {
            let mut deadline = m.row.expiry;
            let mut derived = false;
            if m.all_expire
                && let Some(max) = m.max_expiry
                && deadline.is_none_or(|d| max < d)
            {
                deadline = Some(max);
                derived = true;
            }
            self.absent(&m.row, deadline, derived)?;
        }
        Ok(())
    }
    fn pair(&mut self, a: Option<Row>, b: Option<Row>) -> Result<()> {
        let row = a.as_ref().or(b.as_ref()).expect("nonempty identity");
        let tolerance = match self.op {
            Policy::Scan { target } => return self.scan(row, target),
            Policy::Diff { tolerance_ms, .. } => tolerance_ms,
        };
        if row.id.part.is_none() {
            self.finish_key()?;
            self.common = matches!((&a,&b),(Some(left),Some(right)) if left.kind==right.kind);
        } else if !self.common {
            if !row.id.meta
                && let Some(m) = &mut self.missing
            {
                m.all_expire &= row.expiry.is_some();
                m.max_expiry = m.max_expiry.max(row.expiry);
            }
            return Ok(());
        }
        match (a, b) {
            (Some(left), Some(right)) => self.compare_pair(&left, &right, tolerance),
            (Some(left), None) if left.id.part.is_none() => {
                let all_expire = matches!(left.kind, Kind::Hash | Kind::Set);
                self.missing = Some(Missing {
                    row: left,
                    all_expire,
                    max_expiry: None,
                });
                Ok(())
            }
            (Some(left), None) => self.absent(&left, left.expiry, false),
            (None, Some(right)) => self.record(
                &right,
                &format!("{}_added", unit(&right)),
                true,
                None,
                right.expiry,
                None,
            ),
            _ => unreachable!(),
        }
    }
}

pub fn compare(
    sorter: Sorter,
    op: Policy,
    options: &Options,
    emit: &mut dyn FnMut(&Finding) -> Result<()>,
) -> Result<(Summary, SortStats)> {
    let mut audit = Audit {
        options,
        op,
        emit,
        summary: Summary::default(),
        common: false,
        missing: None,
    };
    let mut pair: [Option<Row>; 2] = [None, None];
    let sort = sorter.finish(|row| {
        crate::checkpoint()?;
        let previous: Option<&Id> = pair[0].as_ref().or(pair[1].as_ref()).map(|v| &v.id);
        if previous.is_some_and(|id| *id != row.id) {
            let [a, b] = std::mem::take(&mut pair);
            audit.pair(a, b)?;
        }
        let side = row.side as usize;
        ensure!(
            side < 2 && pair[side].is_none(),
            "duplicate key or component in {} database {}",
            if side == 0 { "source" } else { "destination" },
            row.id.db
        );
        pair[side] = Some(row);
        Ok(())
    })?;
    let [a, b] = pair;
    if a.is_some() || b.is_some() {
        audit.pair(a, b)?;
    }
    audit.finish_key()?;
    Ok((audit.summary, sort))
}
