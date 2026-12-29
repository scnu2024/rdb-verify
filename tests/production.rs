use crc::{CRC_64_REDIS, Crc};
use rdb_verify::{Operation, Options, verify};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
use tempfile::tempdir;

fn cli(code: i32, args: &[&str]) -> Value {
    let p = Command::new(env!("CARGO_BIN_EXE_rdb-verify"))
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        p.status.code(),
        Some(code),
        "{args:?} {:?} {:?}",
        String::from_utf8_lossy(&p.stdout),
        String::from_utf8_lossy(&p.stderr)
    );
    let r: Value = serde_json::from_slice(&p.stdout).unwrap();
    assert_eq!(r["exit_code"], code);
    r
}
fn snapshot(body: &[u8]) -> Vec<u8> {
    let mut b = b"REDIS0017".to_vec();
    b.extend(body);
    b.push(255);
    b.extend(Crc::<u64>::new(&CRC_64_REDIS).checksum(&b).to_le_bytes());
    b
}
fn file(dir: &Path, name: &str, bytes: &[u8]) -> String {
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p.to_str().unwrap().to_string()
}
fn scan(code: i32, body: &[u8]) -> Value {
    let d = tempdir().unwrap();
    let p = file(d.path(), "test", &snapshot(body));
    cli(code, &["scan", &p])
}
fn cmd(args: &[&[u8]]) -> Vec<u8> {
    let mut data = format!("*{}\r\n", args.len()).into_bytes();
    for b in args {
        data.push(b'$');
        data.extend(format!("{}\r\n", b.len()).as_bytes());
        data.extend_from_slice(b);
        data.extend(b"\r\n");
    }
    data
}
const BASE: &str = "tests/fixtures/extensions.rdb";
const CHANGED: &str = "tests/fixtures/extensions-changed.rdb";

#[test]
fn real_modules_and_bitmaps_are_scope_checked() {
    let strict = cli(3, &["scan", BASE]);
    assert_eq!(strict["source"]["module_comparison"], "strict");
    let decoded = cli(0, &["scan", BASE, "--modules", "serialized"]);
    let s = &decoded["source"];
    assert_eq!(s["by_type"]["bitmap"], 4);
    assert_eq!(s["module_aux_records"], 2);
    assert_eq!(s["metadata_classes"], 1);
    assert_eq!(s["module_types"]["test__rdb@1"], 3);
    cli(
        0,
        &[
            "diff",
            BASE,
            "tests/fixtures/extensions-plain.rdb",
            "--modules",
            "serialized",
        ],
    );
}

#[test]
fn eight_changes_are_visible_in_both_policies() {
    let strict = cli(3, &["diff", BASE, CHANGED]);
    let r = cli(1, &["diff", BASE, CHANGED, "--modules", "serialized"]);
    assert_eq!(strict["summary"], r["summary"]);
    assert_eq!(
        r["summary"]["counts"],
        json!({"bitmap_block_changed":3,
        "bitmap_length_changed":1,"key_metadata_changed":1,"module_aux_changed":2,"module_payload_changed":1})
    );
    assert!(!r.to_string().contains("alpha"));
}

#[test]
fn metadata_and_same_named_hash_field_are_distinct_after_spilling() {
    let opts = Options {
        serialized_modules: true,
        memory: 1,
        ..Default::default()
    };
    let op = Operation::Diff {
        after: Path::new(CHANGED),
        as_of_ms: None,
        tolerance_ms: 0,
    };
    let r = verify(Path::new(BASE), op, &opts).unwrap();
    assert_eq!(r.summary.changes, 8);
    assert!(r.sort.intermediate_runs > 0);
}
#[test]
fn bad_roaring_and_unknown_module_data_cannot_pass() {
    scan(2, &[33, 1, b'k', 0, 1, 1]);
    scan(2, &[243, 0]);
    let d = tempdir().unwrap();
    let p = file(d.path(), "test", &snapshot(&[7, 1, b'k', 1, 17, 0]));
    cli(3, &["scan", &p, "--modules", "serialized"]);
}

#[test]
fn redisjson_v3_and_v4_compare_by_content() {
    fn doc(ver: u64, b: &[u8]) -> Vec<u8> {
        let mut body = vec![7, 1, b'k', 129];
        body.extend((0x45e25238df912c00u64 | ver).to_be_bytes());
        body.extend([5, b.len() as u8]);
        body.extend(b);
        body.push(0);
        body
    }
    let d = tempdir().unwrap();
    let a = file(d.path(), "v3", &snapshot(&doc(3, br#"{"b":false,"a":1}"#)));
    let b = file(
        d.path(),
        "v4",
        &snapshot(&doc(4, &[0xa2, 97, 97, 1, 97, 98, 0xf4])),
    );
    let r = cli(0, &["diff", &a, &b]);
    assert_eq!(r["source"]["redis_json_documents"], 1);
    assert_eq!(r["destination"]["redis_json_documents"], 1);
    let c = file(
        d.path(),
        "v4changed",
        &snapshot(&doc(4, &[0xa2, 97, 97, 2, 97, 98, 0xf4])),
    );
    assert_eq!(cli(1, &["diff", &a, &c])["summary"]["changes"], 1);
    scan(3, &doc(8, b"future"));
    assert!(
        !scan(2, &doc(3, b"private-document"))
            .to_string()
            .contains("private-document")
    );
}

#[test]
fn zero_bits_still_have_a_logical_length() {
    let d = tempdir().unwrap();
    let a = file(
        d.path(),
        "a",
        &snapshot(&[33, 1, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    let b = file(
        d.path(),
        "b",
        &snapshot(&[33, 1, 1, 6, 8, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    assert_eq!(
        cli(1, &["diff", &a, &b])["summary"]["counts"],
        json!({"bitmap_length_changed":1})
    );
}
#[test]
fn scratch_quota_cleans_up_runs_and_events() {
    let d = tempdir().unwrap();
    let opts = Options {
        memory: 1,
        max_scratch: Some(200),
        events: Some(d.path().join("out")),
        temp_dir: Some(d.path().to_owned()),
        ..Default::default()
    };
    let err = verify(
        Path::new("tests/fixtures/field-ttl-expanded.rdb"),
        Operation::Scan { target: None },
        &opts,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("sort write budget"));
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
}

#[test]
fn real_multipart_aof_and_restore() {
    let path = "tests/fixtures/log/appendonly.aof.manifest";
    let r = cli(0, &["aof", path]);
    assert_eq!(r["status"], "format_valid");
    assert_eq!(r["source"]["files"], 2);
    assert_eq!(r["source"]["commands"], 7);
    assert_eq!(r["source"]["restores"], 1);
    assert_eq!(r["source"]["transactions"], 1);
    assert_eq!(r["base"]["source"]["checksum"], "verified");
    assert_eq!(
        cli(0, &["aof", path, "--compare", path])["status"],
        "same_history"
    );
}
#[test]
fn aof_history_has_unambiguous_binary_framing() {
    let d = tempdir().unwrap();
    let a = file(d.path(), "a", &cmd(&[b"SET", b"ab", b"c\r\n\x00"]));
    let b = file(
        d.path(),
        "b",
        &[
            b"#TS:12345\r\n".to_vec(),
            cmd(&[b"set", b"ab", b"c\r\n\x00"]),
        ]
        .concat(),
    );
    let c = file(d.path(), "c", &cmd(&[b"SET", b"a", b"bc\r\n\x00"]));
    assert_eq!(
        cli(0, &["aof", &a, "--compare", &b])["command_history_equal"],
        true
    );
    assert_eq!(
        cli(1, &["aof", &a, "--compare", &c])["status"],
        "different_history"
    );
}
#[test]
fn aof_rejects_torn_transactions_and_reports_boundary() {
    let d = tempdir().unwrap();
    let initial = cmd(&[b"SET", b"user", b"private"]);
    let tx = cmd(&[b"MULTI"]);
    let set = cmd(&[b"SET", b"k", b"hidden"]);
    for tail in [
        cmd(&[b"EXEC"]),
        [tx.clone(), tx.clone()].concat(),
        [tx.clone(), set.clone()].concat(),
        set[..set.len() - 1].to_vec(),
    ] {
        let bytes = [initial.clone(), tail].concat();
        let p = file(d.path(), "file", &bytes);
        let r = cli(2, &["aof", &p]);
        assert!(
            r["error"]
                .as_str()
                .unwrap()
                .contains(&format!("boundary {}", initial.len()))
        );
        assert!(!r.to_string().contains("private") && !r.to_string().contains("hidden"));
        assert_eq!(fs::read(p).unwrap(), bytes);
    }
}
#[test]
fn aof_valid_resp_cannot_hide_a_corrupt_restore() {
    let d = tempdir().unwrap();
    for c in [
        cmd(&[b"RESTORE", b"x", b"0", b"abcdefgh0123456789"]),
        cmd(&[b"FUNCTION", b"RESTORE", b"invalid"]),
    ] {
        let p = file(d.path(), "log", &c);
        cli(2, &["aof", &p]);
    }
}
#[test]
fn hybrid_aof_compares_the_base_and_the_tail() {
    let d = tempdir().unwrap();
    let log = cmd(&[b"DEL", b"a"]);
    let a = file(
        d.path(),
        "a",
        &[snapshot(&[0, 1, b'k', 1, b'v']), log.clone()].concat(),
    );
    let b = file(
        d.path(),
        "b",
        &[snapshot(&[0, 1, b'k', 1, b'x']), log].concat(),
    );
    let r = cli(1, &["aof", &a, "--compare", &b]);
    assert_eq!(r["base"]["summary"]["changes"], 1);
    assert_eq!(r["command_history_equal"], true);
    let mut bad = fs::read(&a).unwrap();
    bad[13] ^= 1;
    let p = file(d.path(), "bad", &bad);
    cli(2, &["aof", &p]);
}
#[test]
fn manifest_rejects_bad_paths_repeats_gaps_and_missing_files() {
    let d = tempdir().unwrap();
    file(d.path(), "p", &cmd(&[b"DEL", b"foo"]));
    for m in [
        "file ../p seq 1 type b\n",
        "file p seq 1 type b\nfile p seq 2 type i\n",
        "file p seq 1 type i\nfile q seq 3 type i\n",
        "file missing seq 1 type i\n",
        "file p seq 1 type b\nfile q seq 2 type b\n",
        "file p seq 1 type b",
    ] {
        let p = file(d.path(), "logs.manifest", m.as_bytes());
        cli(2, &["aof", &p]);
    }
    let p = file(
        d.path(),
        "logs.manifest",
        b"file deleted seq 4 type h\nfile p seq 6 type i\n",
    );
    cli(0, &["aof", &p]);
}
#[cfg(unix)]
#[test]
fn manifest_cannot_follow_a_symlink() {
    let d = tempdir().unwrap();
    let p = file(d.path(), "p", &cmd(&[b"DEL", b"foo"]));
    std::os::unix::fs::symlink(p, d.path().join("link")).unwrap();
    let m = file(d.path(), "list.manifest", b"file link seq 1 type b\n");
    cli(2, &["aof", &m]);
}
#[test]
fn invalid_bulk_lengths_and_empty_logs_are_not_green() {
    let d = tempdir().unwrap();
    for b in [
        b"*1\r\n$-5\r\n".as_slice(),
        b"*0\r\n",
        b"*2\r\n$3\r\nDEL\r\n$9999999999\r\n",
        b"*2\r\n$6\r\nSELECT\r\n$1\r\nx\r\n",
        b"#TS:-1\r\n",
    ] {
        let f = file(d.path(), "file", b);
        cli(2, &["aof", &f]);
    }
    let empty = file(d.path(), "file", b"");
    cli(3, &["aof", &empty]);
}
#[test]
fn live_rejects_credentials_in_urls_and_plaintext_remote_connections() {
    for addr in [
        "redis://user:private-token@127.0.0.1:1",
        "redis://192.0.2.1:6379",
    ] {
        let result = cli(2, &["live", addr, "redis://127.0.0.1:1"]);
        assert!(!result.to_string().contains("private-token"));
    }
    cli(2, &["live", "a", "b", "--pipeline", "0"]);
}
