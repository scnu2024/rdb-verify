use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crc::{CRC_64_REDIS, Crc};
use rdb_verify::{Operation, Options, Report, verify};
use serde_json::{Value, json};
use tempfile::tempdir;

fn fixture(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{file}.rdb"))
}
fn cli(args: &[&str], code: i32) -> Value {
    let p = Command::new(env!("CARGO_BIN_EXE_rdb-verify"))
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        p.status.code(),
        Some(code),
        "{args:?} {:?} {:?}",
        String::from_utf8_lossy(&p.stdout),
        String::from_utf8_lossy(&p.stderr)
    );
    let doc: Value = serde_json::from_slice(&p.stdout).unwrap();
    assert_eq!(doc["exit_code"], code);
    doc
}
fn snapshot(body: &[u8]) -> Vec<u8> {
    let mut data = b"REDIS0012".to_vec();
    data.extend(body);
    data.push(255);
    data.extend(Crc::<u64>::new(&CRC_64_REDIS).checksum(&data).to_le_bytes());
    data
}
fn short(b: &mut Vec<u8>, data: &[u8]) {
    assert!(data.len() < 64);
    b.push(data.len() as u8);
    b.extend(data);
}
fn string(k: &[u8], v: &[u8]) -> Vec<u8> {
    let mut b = vec![0];
    short(&mut b, k);
    short(&mut b, v);
    b
}
fn ttl(key: &[u8], value: &[u8], ms: u64) -> Vec<u8> {
    let mut b = vec![252];
    b.extend(ms.to_le_bytes());
    b.extend(string(key, value));
    b
}
fn map(items: &[(&[u8], &[u8], u8)]) -> Vec<u8> {
    let mut b = vec![24, 1, b'h'];
    b.extend(1000u64.to_le_bytes());
    b.push(items.len() as u8);
    for (f, v, t) in items {
        b.push(*t);
        short(&mut b, f);
        short(&mut b, v);
    }
    b
}

fn compare(a: &[u8], b: &[u8], cutoff: Option<u64>, tolerance_ms: u64) -> Report {
    let d = tempdir().unwrap();
    let left = d.path().join("a");
    let right = d.path().join("b");
    fs::write(&left, snapshot(a)).unwrap();
    fs::write(&right, snapshot(b)).unwrap();
    verify(
        &left,
        Operation::Diff {
            after: &right,
            as_of_ms: cutoff,
            tolerance_ms,
        },
        &Options::default(),
    )
    .unwrap()
}

#[test]
fn redis_snapshots_equivalent_across_real_encodings() {
    for version in ["6.2.24", "7.2.17", "7.4.12", "8.6.10", "8.12.2"] {
        let right = fixture(&format!("v{version}"));
        let r = cli(
            &[
                "diff",
                fixture("v6.2.24").to_str().unwrap(),
                right.to_str().unwrap(),
            ],
            0,
        );
        assert_eq!(r["destination"]["redis_version"], version);
        assert_eq!(r["destination"]["keys"], 10);
        assert_eq!(r["destination"]["by_db"], json!({"0":9,"2":1}));
        assert_eq!(r["destination"]["checksum"], "verified");
    }
}

#[test]
fn preflight_thresholds_are_feature_specific() {
    let file = fixture("modern-ttl");
    let name = file.to_str().unwrap();
    let both = cli(&["scan", name, "--target-redis", "7.2"], 1);
    assert_eq!(both["summary"]["changes"], 4);
    let sets = cli(&["scan", name, "--target-redis", "7.4"], 1);
    assert_eq!(
        sets["summary"]["counts"],
        json!({"field_ttl_present":2,"member_ttl_unsupported":2})
    );
    let pass = cli(&["scan", name, "--target-redis", "8.12"], 0);
    assert_eq!(pass["summary"]["notices"], 4);
    assert_eq!(pass["summary"]["changes"], 0);
}

#[test]
fn modern_member_and_field_deadlines() {
    let a = fixture("modern-ttl");
    let b = fixture("modern-adjusted");
    let r = cli(&["diff", a.to_str().unwrap(), b.to_str().unwrap()], 1);
    assert_eq!(
        r["summary"]["counts"],
        json!({"field_ttl_removed":1,"field_ttl_later":1,
        "member_ttl_removed":1,"member_ttl_earlier":1})
    );
    cli(
        &[
            "diff",
            b.to_str().unwrap(),
            fixture("modern-ordinary").to_str().unwrap(),
        ],
        0,
    );
}

#[test]
fn deadlines_survive_both_real_hash_encodings() {
    let a = fixture("base");
    let b = fixture("persistent");
    let report = cli(
        &[
            "diff",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--show-keys",
        ],
        1,
    );
    assert_eq!(report["summary"]["counts"], json!({"field_ttl_removed":2}));
    for f in report["summary"]["examples"].as_array().unwrap() {
        assert_eq!(f["part"], "text:f1");
        assert_eq!(f["before_ms"], 4102444800000u64);
        assert_eq!(f["after_ms"], Value::Null);
    }
    cli(
        &[
            "diff",
            a.to_str().unwrap(),
            fixture("restored").to_str().unwrap(),
        ],
        0,
    );
    let matched = cli(
        &[
            "diff",
            a.to_str().unwrap(),
            fixture("offset").to_str().unwrap(),
            "--tolerance-ms",
            "1500",
        ],
        0,
    );
    assert_eq!(matched["summary"]["tolerated_deadlines"], 2);
    cli(
        &[
            "diff",
            a.to_str().unwrap(),
            fixture("offset").to_str().unwrap(),
            "--tolerance-ms",
            "1499",
        ],
        1,
    );
}

#[test]
fn disabled_crc_is_incomplete_by_default_and_bad_crc_is_never_accepted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data");
    let mut bytes = snapshot(&string(b"thing", b"stuff"));
    let end = bytes.len() - 8;
    bytes[end..].fill(0);
    fs::write(&path, &bytes).unwrap();
    let path = path.to_str().unwrap();
    assert_eq!(cli(&["scan", path], 3)["source"]["checksum"], "disabled");
    cli(&["scan", path, "--allow-unchecked"], 0);
    bytes[end] = 1;
    fs::write(path, bytes).unwrap();
    assert!(
        cli(&["scan", path, "--allow-unchecked"], 2)["error"]
            .as_str()
            .unwrap()
            .contains("CRC64")
    );
}

#[test]
fn unsupported_records_never_produce_a_match() {
    let d = tempdir().unwrap();
    let p = d.path().join("f");
    let s = p.to_str().unwrap();
    let module = [7, 1, b'm', 1, 2, 5, 5, 2, b'h', b'i', 0];
    let mut body = module.to_vec();
    body.extend(string(b"ordinary", b"ok"));
    fs::write(&p, snapshot(&body)).unwrap();
    let r = cli(&["diff", s, s], 3);
    assert_eq!(r["status"], "incomplete");
    assert_eq!(r["source"]["keys"], 2);
    assert_eq!(r["source"]["unsupported"]["module"], 1);
    for data in [
        snapshot(&[245, 1, 42]),
        snapshot(&[247, 5, 2, 1, 0]),
        snapshot(&[33, 1, 65, 1, 1, 88]),
        snapshot(&[205]),
        b"REDIS9999".to_vec(),
    ] {
        fs::write(&p, data).unwrap();
        cli(&["scan", s], 3);
    }
}

#[test]
fn malformed_trailer_oversized_blob_and_compression_are_rejected() {
    let d = tempdir().unwrap();
    let p = d.path().join("f");
    let mut trailing = snapshot(&[]);
    trailing.push(42);
    for data in [
        vec![],
        b"REDIS0012".to_vec(),
        b"NOTDB0012".to_vec(),
        trailing,
        snapshot(&[0, 1, 1, 128, 0, 32, 0, 0]),
        snapshot(&[0, 1, 1, 195, 2, 3, 32, 4]),
        snapshot(&[1, 0, 0]),
        snapshot(&[252, 0, 0, 0, 0, 0, 0, 0, 0]),
    ] {
        fs::write(&p, data).unwrap();
        cli(&["scan", p.to_str().unwrap(), "--max-blob-mib", "1"], 2);
    }
}

#[test]
fn every_truncation_of_real_fixture_fails() {
    let d = tempdir().unwrap();
    let p = d.path().join("f");
    let data = fs::read(fixture("base")).unwrap();
    for n in 0..data.len() {
        fs::write(&p, &data[..n]).unwrap();
        assert!(
            verify(&p, Operation::Scan { target: None }, &Options::default()).is_err(),
            "prefix length {n}"
        );
    }
}

#[test]
fn changes_are_binary_safe_and_payloads_stay_hidden() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    let b = d.path().join("b");
    let mut raw = vec![0xff, 0, 12];
    let mut left = string(&raw, b"sensitive-old");
    let mut right = string(&raw, b"sensitive-new");
    raw.clear();
    raw.extend(b"private-name\n\t");
    left.extend(string(&raw, b"data"));
    right.extend(string(&raw, b"other"));
    fs::write(&a, snapshot(&left)).unwrap();
    fs::write(&b, snapshot(&right)).unwrap();
    let (l, r) = (a.to_str().unwrap(), b.to_str().unwrap());
    let masked = cli(&["diff", l, r], 1).to_string();
    assert!(
        !masked.contains("private-name") && !masked.contains("sensitive") && masked.contains("id:")
    );
    let detail = cli(&["diff", l, r, "--show-keys"], 1).to_string();
    assert!(
        detail.contains("hex:ff000c")
            && detail.contains("private-name")
            && !detail.contains("sensitive")
    );
}

#[test]
fn event_file_is_complete_even_with_zero_preview() {
    let d = tempdir().unwrap();
    let p = d.path().join("changes.jsonl");
    let s = p.to_str().unwrap();
    let args = [
        "diff",
        "tests/fixtures/base.rdb",
        "tests/fixtures/persistent.rdb",
        "--limit",
        "0",
        "--events",
        s,
    ];
    let r = cli(&args, 1);
    assert_eq!(r["summary"]["omitted"], 2);
    assert_eq!(r["summary"]["examples"], json!([]));
    let contents = fs::read_to_string(&p).unwrap();
    assert_eq!(contents.lines().count(), 2);
    for line in contents.lines() {
        assert_eq!(
            serde_json::from_str::<Value>(line).unwrap()["code"],
            "field_ttl_removed"
        );
    }
    cli(&args, 2);
    assert_eq!(fs::read_to_string(&p).unwrap(), contents);
}

#[test]
fn a_late_duplicate_does_not_publish_partial_output() {
    let d = tempdir().unwrap();
    let p = d.path().join("f");
    let target = d.path().join("events");
    let a = string(b"z", b"xxx");
    let mut data = map(&[(b"k", b"v", 1)]);
    data.extend(&a);
    data.extend(&a);
    for invalid in [data, map(&[(b"x", b"1", 0), (b"x", b"2", 1)])] {
        fs::write(&p, snapshot(&invalid)).unwrap();
        let opts = Options {
            memory: 1,
            events: Some(target.clone()),
            temp_dir: Some(d.path().to_owned()),
            ..Default::default()
        };
        let e = verify(&p, Operation::Scan { target: None }, &opts).unwrap_err();
        assert!(e.to_string().contains("duplicate"));
        assert!(!target.exists());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }
}

#[test]
fn cutoff_is_explicit_and_only_applies_to_missing_source_entries() {
    let a = ttl(b"k", b"v", 1000);
    let r = compare(&a, &[], None, 0);
    assert_eq!(r.summary.counts["key_missing_expiry_uncertain"], 1);
    assert_eq!(compare(&a, &[], Some(999), 0).exit_code, 1);
    let r = compare(&a, &[], Some(1000), 0);
    assert_eq!(r.exit_code, 0);
    assert_eq!(r.summary.counts["key_elapsed"], 1);
    assert_eq!(compare(&[], &a, Some(2000), 0).exit_code, 1);
    let b = string(b"k", b"v");
    assert_eq!(
        compare(&a, &b, Some(2000), 999999).summary.counts["key_ttl_removed"],
        1
    );
}

#[test]
fn expired_hash_members_can_explain_a_missing_container() {
    let raw = map(&[(b"a", b"v", 1), (b"b", b"x", 3)]);
    let single = map(&[(b"b", b"x", 3)]);
    let mixed = map(&[(b"a", b"v", 1), (b"b", b"x", 0)]);
    assert_eq!(compare(&raw, &[], Some(1001), 0).exit_code, 1);
    assert_eq!(
        compare(&raw, &[], Some(1002), 0).summary.counts["key_all_members_elapsed"],
        1
    );
    assert_eq!(compare(&mixed, &[], Some(2000), 0).exit_code, 1);
    assert_eq!(
        compare(&raw, &single, Some(1001), 0).summary.counts["field_elapsed"],
        1
    );
}

#[test]
fn changes_at_different_levels_are_independent() {
    let mut a = vec![252];
    a.extend(2000u64.to_le_bytes());
    a.extend(map(&[(b"a", b"1", 0)]));
    let b = map(&[(b"a", b"2", 5)]);
    let r = compare(&a, &b, None, u64::MAX);
    assert_eq!(r.summary.changes, 3);
    for name in ["key_ttl_removed", "field_ttl_added", "field_value_changed"] {
        assert_eq!(r.summary.counts[name], 1);
    }
    let r = compare(&b, &string(b"h", b"1"), None, 0);
    assert_eq!(r.summary.changes, 1);
    assert_eq!(r.summary.counts["type_changed"], 1);
}

#[test]
fn redis_database_is_part_of_identity() {
    let a = string(b"same", b"x");
    let mut b = vec![254, 3];
    b.extend(&a);
    let r = compare(&a, &b, None, 0);
    assert_eq!(r.summary.counts["key_added"], 1);
    assert_eq!(r.summary.counts["key_missing"], 1);
}

#[test]
fn historical_seconds_and_milliseconds_compare_equally() {
    let mut left = vec![253];
    left.extend(123u32.to_le_bytes());
    left.extend(string(b"a", b"v"));
    let right = ttl(b"a", b"v", 123000);
    assert_eq!(compare(&left, &right, None, 0).exit_code, 0);
    assert_eq!(
        compare(&left, &ttl(b"a", b"v", 122900), None, 0)
            .summary
            .counts["key_ttl_earlier"],
        1
    );
}

#[test]
fn list_order_is_significant_but_set_order_is_not() {
    let a = [1, 1, b'k', 2, 1, b'a', 1, b'b'];
    let mut b = a;
    b.swap(5, 7);
    assert_eq!(
        compare(&a, &b, None, 0).summary.counts["element_value_changed"],
        2
    );
    let mut a = a;
    a[0] = 2;
    b[0] = 2;
    assert_eq!(compare(&a, &b, None, 0).exit_code, 0);
    b[5] = b'c';
    let r = compare(&a, &b, None, 0);
    assert_eq!(r.summary.counts["member_added"], 1);
    assert_eq!(r.summary.counts["member_missing"], 1);
}

#[test]
fn legacy_and_binary_scores_share_identity() {
    let a = [3, 1, b's', 1, 1, b'x', 3, b'1', b'.', b'5'];
    let mut b = vec![5, 1, b's', 1, 1, b'x'];
    b.extend(1.5f64.to_le_bytes());
    assert_eq!(compare(&a, &b, None, 0).exit_code, 0);
    b.truncate(6);
    b.extend(1.75f64.to_le_bytes());
    assert_eq!(compare(&a, &b, None, 0).summary.counts["score_changed"], 1);
}

#[test]
fn integer_strings_and_empty_keys() {
    let a = [0, 0, 192, 254];
    assert_eq!(compare(&a, &string(b"", b"-2"), None, 0).exit_code, 0);
    assert_eq!(compare(&a, &string(b"", b"-02"), None, 0).exit_code, 1);
}

#[test]
fn multi_pass_external_sort_is_deterministic_and_cleans_up() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    let b = d.path().join("b");
    let mut left = Vec::new();
    let mut right = Vec::new();
    for i in 0u32..160 {
        left.extend(string(&i.to_le_bytes(), b"x"));
        right.extend(string(
            &(159 - i).to_le_bytes(),
            if i % 7 == 0 { b"y" } else { b"x" },
        ));
    }
    fs::write(&a, snapshot(&left)).unwrap();
    fs::write(&b, snapshot(&right)).unwrap();
    let op = Operation::Diff {
        after: &b,
        as_of_ms: None,
        tolerance_ms: 0,
    };
    let reference = verify(&a, op, &Options::default()).unwrap();
    let mut opts = Options {
        temp_dir: Some(d.path().to_owned()),
        ..Default::default()
    };
    for size in [1, 512, 2048] {
        opts.memory = size;
        let r = verify(&a, op, &opts).unwrap();
        assert!(r.sort.intermediate_runs > 0);
        assert_eq!(r.summary.changes, 23);
        assert_eq!(json!(r.summary), json!(reference.summary));
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2);
    }
}

#[test]
fn failing_scratch_path_is_an_error() {
    let dir = tempdir().unwrap();
    let opts = Options {
        temp_dir: Some(dir.path().join("missing")),
        memory: 1,
        ..Default::default()
    };
    assert!(verify(&fixture("base"), Operation::Scan { target: None }, &opts).is_err());
}

#[test]
fn invalid_args_fail_instead_of_guessing() {
    for args in [
        ["scan", "tests/fixtures/base.rdb", "--memory-mib", "0"],
        [
            "scan",
            "tests/fixtures/base.rdb",
            "--target-redis",
            "latest",
        ],
    ] {
        let p = Command::new(env!("CARGO_BIN_EXE_rdb-verify"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(p.status.code(), Some(2));
        assert!(p.stdout.is_empty());
    }
}

#[test]
fn reference_downgrade_loses_only_field_deadlines() {
    let compact = fixture("field-ttl");
    let expanded = fixture("field-ttl-expanded");
    cli(
        &[
            "diff",
            compact.to_str().unwrap(),
            expanded.to_str().unwrap(),
        ],
        0,
    );
    let old = fixture("v7.2.17");
    for src in [compact, expanded] {
        let diff = cli(&["diff", src.to_str().unwrap(), old.to_str().unwrap()], 1);
        assert_eq!(diff["summary"]["counts"], json!({"field_ttl_removed":2}));
    }
}

#[test]
fn pending_stream_delivery_is_compared() {
    let r = cli(
        &[
            "diff",
            "tests/fixtures/pending.rdb",
            "tests/fixtures/acked.rdb",
        ],
        1,
    );
    assert_eq!(r["summary"]["counts"], json!({"stream_state_missing":2}));
}

#[test]
fn function_libraries_are_global_exact_and_always_masked() {
    let library = |v: &[u8]| {
        let mut data = vec![245];
        short(&mut data, v);
        data
    };
    let a = library(b"#!lua name=test\n-- private-code");
    let b = library(b"#!lua name=second\n-- private-code");
    let left = [a.clone(), b.clone()].concat();
    let right = [b, a].concat();
    assert_eq!(compare(&left, &right, None, 0).exit_code, 0);
    let d = tempdir().unwrap();
    let l = d.path().join("l");
    let r = d.path().join("r");
    fs::write(&l, snapshot(&left)).unwrap();
    fs::write(&r, snapshot(&[])).unwrap();
    let diff = cli(
        &[
            "diff",
            l.to_str().unwrap(),
            r.to_str().unwrap(),
            "--show-keys",
        ],
        1,
    );
    assert_eq!(diff["source"]["function_libraries"], 2);
    assert_eq!(diff["summary"]["counts"], json!({"library_missing":2}));
    assert!(!diff.to_string().contains("private-code"));
}

#[test]
fn member_shift_reports_signed_milliseconds() {
    let d = cli(
        &[
            "diff",
            "tests/fixtures/modern-ttl.rdb",
            "tests/fixtures/modern-adjusted.rdb",
        ],
        1,
    );
    let mut deltas = d["summary"]["examples"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["delta_ms"].as_i64())
        .collect::<Vec<_>>();
    deltas.sort();
    assert_eq!(deltas, [-700, 1500]);
}

#[test]
fn unknown_data_outranks_a_real_change() {
    let a = [vec![7, 1, b'm', 1, 0], string(b"visible", b"a")].concat();
    let b = string(b"visible", b"b");
    let r = compare(&a, &b, None, 0);
    assert_eq!(r.exit_code, 3);
    assert_eq!(r.summary.counts["key_value_changed"], 1);
    assert!(!r.incomplete_reasons.is_empty());
}

#[test]
fn truncated_destination_cannot_leave_an_events_file() {
    let d = tempdir().unwrap();
    let bad = d.path().join("bad");
    let events = d.path().join("report");
    fs::write(&bad, b"REDIS0012").unwrap();
    let r = cli(
        &[
            "diff",
            "tests/fixtures/base.rdb",
            bad.to_str().unwrap(),
            "--events",
            events.to_str().unwrap(),
        ],
        2,
    );
    assert!(r["error"].as_str().unwrap().contains("destination"));
    assert!(!events.exists());
}

#[test]
fn old_value_forms_match_modern_logical_contents() {
    let zipmap = [9, 1, b'h', 8, 1, 1, b'f', 1, 1, b'v', 0, 255];
    let hash = [4, 1, b'h', 1, 1, b'f', 1, b'v'];
    assert_eq!(compare(&zipmap, &hash, None, 0).exit_code, 0);
    let mut old = vec![22, 1, b'h', 1, 64, 100];
    old.extend([1, b'f', 1, b'v']);
    let mut current = vec![24, 1, b'h'];
    current.extend(100u64.to_le_bytes());
    current.extend([1, 1, 1, b'f', 1, b'v']);
    assert_eq!(compare(&old, &current, None, 0).exit_code, 0);
}

#[test]
fn overflow_and_missing_template_rejected() {
    let d = tempdir().unwrap();
    let p = d.path().join("f");
    let mut overflow = vec![24, 1, b'h'];
    overflow.extend(u64::MAX.to_le_bytes());
    overflow.extend([1, 17, 1, b'a', 1, b'b']);
    for body in [
        overflow,
        vec![32, 1, b'h', 1],
        vec![18, 1, b'l', 1, 7, 1, b'x'],
    ] {
        fs::write(&p, snapshot(&body)).unwrap();
        cli(&["scan", p.to_str().unwrap()], 2);
    }
}

#[test]
fn no_evict_flag_and_metadata_are_distinguished() {
    let mut a = vec![241];
    a.extend(string(b"a", b"b"));
    let mut b = vec![248, 2];
    b.extend(string(b"a", b"b"));
    assert_eq!(
        compare(&a, &b, None, 0).summary.counts["no_evict_removed"],
        1
    );
    assert_eq!(compare(&b, &string(b"a", b"b"), None, 0).exit_code, 0);
}
