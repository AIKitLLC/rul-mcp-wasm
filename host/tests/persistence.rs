//! Issue #6 gate (host layer): registry snapshot/restore.
//!
//! - round-trip: register + unregister (leaving an fn_id gap) ->
//!   snapshot -> fresh Host -> restore -> EXECUTE results are exact,
//!   fn_ids / next_id / registry_version are preserved, and a
//!   post-restore registration gets the restored next_id (never a
//!   reused one).
//! - mutations persist automatically once a snapshot path is set:
//!   the file on disk reflects every register/unregister, so a
//!   process that dies without any shutdown hook (kill -9) still
//!   leaves a complete snapshot behind.
//! - crash safety: a torn/orphaned temp file next to the snapshot
//!   (what a kill -9 mid-write actually leaves) never affects the
//!   snapshot; a torn MAIN file is a loud load error, never a
//!   silently empty registry.
//! - restore never trusts disk bytes: a snapshot whose program was
//!   tampered into a capability violation (or garbage) fails
//!   restore through the guest's re-verification, and the host is
//!   rolled back to empty.
//! - structural validation: wrong format version, duplicate fn_id,
//!   fn_id >= next_id are all load errors.

use std::path::PathBuf;

use rul_mcp_host::{Host, RegistrySnapshot, SnapshotEntry};

const SUM_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $s = ReduceSum f64x1 a=$v
output $s
";

const DOUBLE_SRC: &str = "\
cap 0x0
arena 0 len=8 lane=f64x8
node $v = ArenaInput f64x8 a=0
node $two = ConstF64 f64x1 const=2.0
node $d = Mul f64x8 a=$v b=$two
node $s = ReduceSum f64x1 a=$d
output $s
";

fn guest_wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUL_MCP_GUEST_WASM") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-unknown-unknown/release/rul_mcp_guest.wasm")
}

fn load_host() -> Host {
    Host::load_guest_file(&guest_wasm_path()).expect("guest module loads")
}

fn temp_dir(test: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rul-mcp-persistence-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn frame8() -> Vec<f64> {
    (1..=8).map(|i| i as f64).collect()
}

#[test]
fn snapshot_roundtrip_preserves_ids_version_and_exact_results() {
    let dir = temp_dir("roundtrip");
    let file = dir.join("registry.json");

    let mut host = load_host();
    host.set_snapshot_path(file.clone());
    let sum_id = host
        .register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
        .unwrap();
    let double_id = host
        .register_function("double_sum", "Double then sum", &["double"], DOUBLE_SRC)
        .unwrap();
    let gap_id = host
        .register_function("gap", "Removed before snapshot", &["gap"], SUM_SRC)
        .unwrap();
    host.unregister_function(gap_id).unwrap();
    assert_eq!((sum_id, double_id, gap_id), (0, 1, 2));
    // 3 registers + 1 unregister = version 4, next_id 3, one gap at 2.
    assert_eq!(host.registry_version(), 4);

    // The snapshot on disk is the state a restart would see.
    let snap = Host::load_snapshot(&file).expect("snapshot loads");
    assert_eq!(snap.registry_version, 4);
    assert_eq!(snap.next_id, 3);
    assert_eq!(snap.functions.len(), 2);
    assert_eq!(snap.functions[0].fn_id, 0);
    assert_eq!(snap.functions[1].fn_id, 1);
    assert_eq!(snap, host.snapshot(), "snapshot() matches the file");

    // Restore into a fresh host: identical handles, exact results.
    let mut host2 = load_host();
    host2.restore_snapshot(&snap).expect("restore succeeds");
    assert_eq!(host2.function_count(), 2);
    assert_eq!(host2.registry_version(), 4);
    let out = host2.execute(sum_id, &frame8()).unwrap();
    assert_eq!(out.result, 36.0);
    assert_eq!(out.registry_version, 4);
    let out = host2.execute(double_id, &frame8()).unwrap();
    assert_eq!(out.result, 72.0);
    // The gap stays a gap: id 2 is unknown, not silently reused.
    assert!(host2.execute(gap_id, &frame8()).is_err());
    assert!(host2.meta(gap_id).is_none());
    // SEARCH works on the restored index.
    let hits = host2.search("double", 5);
    assert_eq!(hits[0].name, "double_sum");

    // The next registration continues the id space: 3, never 2.
    host2.set_snapshot_path(file.clone());
    let new_id = host2
        .register_function(
            "after_restore",
            "Registered post-restore",
            &["new"],
            SUM_SRC,
        )
        .unwrap();
    assert_eq!(new_id, 3);
    assert_eq!(host2.registry_version(), 5);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_mutation_rewrites_the_snapshot_file() {
    let dir = temp_dir("mutation");
    let file = dir.join("registry.json");

    let mut host = load_host();
    host.set_snapshot_path(file.clone());
    host.register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
        .unwrap();
    // No explicit save call: registration itself persisted.
    let snap = Host::load_snapshot(&file).expect("snapshot after register");
    assert_eq!(snap.functions.len(), 1);
    assert_eq!(snap.registry_version, 1);

    host.unregister_function(0).unwrap();
    let snap = Host::load_snapshot(&file).expect("snapshot after unregister");
    assert_eq!(snap.functions.len(), 0);
    assert_eq!(snap.registry_version, 2);
    assert_eq!(snap.next_id, 1, "next_id survives an empty registry");

    // A failed registration mutates nothing, including the file.
    let before = std::fs::read(&file).unwrap();
    assert!(host
        .register_function("broken", "not a program", &[], "this is not rul")
        .is_err());
    assert_eq!(std::fs::read(&file).unwrap(), before);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn torn_temp_file_never_tears_the_snapshot() {
    let dir = temp_dir("torn");
    let file = dir.join("registry.json");

    let mut host = load_host();
    host.set_snapshot_path(file.clone());
    host.register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
        .unwrap();
    let good = std::fs::read(&file).unwrap();

    // What kill -9 mid-write leaves behind: a half-written temp
    // file with the writer's naming pattern, next to the intact
    // snapshot. Loading must return the good snapshot.
    let orphan = dir.join("registry.tmp-999999");
    std::fs::write(&orphan, b"{\"format\":1,\"registry_vers").unwrap();
    let snap = Host::load_snapshot(&file).expect("snapshot survives orphan temp");
    assert_eq!(snap.functions.len(), 1);
    assert_eq!(std::fs::read(&file).unwrap(), good);

    // A torn MAIN file (only possible if something bypassed the
    // atomic write) is a loud error — never a silent empty registry.
    std::fs::write(&file, b"{\"format\":1,\"registry_vers").unwrap();
    let err = Host::load_snapshot(&file).expect_err("torn main file must fail");
    assert!(
        err.to_string().contains("persistence"),
        "error names the layer: {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restore_re_verifies_and_rolls_back_on_tampered_programs() {
    let mut host = load_host();
    host.register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
        .unwrap();
    let good = host.snapshot();

    // Tamper: same metadata, but the program now declares a
    // non-CAP_NONE capability mask. Disk bytes are not trusted —
    // the guest's admission gate must reject it on restore.
    let mut tampered = good.clone();
    tampered.functions[0].source = tampered.functions[0]
        .source
        .replacen("cap 0x0", "cap 0x1", 1);
    let mut host2 = load_host();
    let err = host2
        .restore_snapshot(&tampered)
        .expect_err("capability-tampered program must fail restore");
    assert!(
        err.to_string().contains("capability"),
        "guest gate named the cause: {err}"
    );
    // Rolled back to exactly empty: nothing half-restored is served.
    assert_eq!(host2.function_count(), 0);
    assert_eq!(host2.registry_version(), 0);

    // Tamper the second of two programs: the first restores fine,
    // the second is garbage — rollback removes the first again.
    let mut two = good.clone();
    two.functions.push(SnapshotEntry {
        fn_id: 1,
        name: "garbage".into(),
        description: "not a program".into(),
        tags: vec![],
        source: "this is not rul source".into(),
    });
    two.next_id = 2;
    two.registry_version = 2;
    let mut host3 = load_host();
    assert!(host3.restore_snapshot(&two).is_err());
    assert_eq!(host3.function_count(), 0);
    assert!(host3.execute(0, &frame8()).is_err());

    // Restore into a non-empty registry is refused outright.
    let mut host4 = load_host();
    host4
        .register_function("sum_values", "Sum eight values", &["sum"], SUM_SRC)
        .unwrap();
    assert!(host4.restore_snapshot(&good).is_err());
}

#[test]
fn load_snapshot_rejects_structural_corruption() {
    let dir = temp_dir("corrupt");
    let file = dir.join("registry.json");
    let write = |text: &str| {
        std::fs::write(&file, text).unwrap();
        Host::load_snapshot(&file)
    };

    // Wrong format version.
    assert!(write(r#"{"format":99,"registry_version":0,"next_id":0,"functions":[]}"#).is_err());
    // Duplicate fn_id.
    assert!(write(
        r#"{"format":1,"registry_version":2,"next_id":3,"functions":[
            {"fn_id":1,"name":"a","description":"","tags":[],"source":"x"},
            {"fn_id":1,"name":"b","description":"","tags":[],"source":"y"}]}"#
    )
    .is_err());
    // fn_id not below next_id (would collide with a future id).
    assert!(write(
        r#"{"format":1,"registry_version":1,"next_id":1,"functions":[
            {"fn_id":1,"name":"a","description":"","tags":[],"source":"x"}]}"#
    )
    .is_err());
    // Not JSON at all, and valid JSON of the wrong shape.
    assert!(write("registry please").is_err());
    assert!(write(r#"{"format":1}"#).is_err());
    // An empty-but-valid snapshot is legitimate (all unregistered).
    let snap: RegistrySnapshot =
        write(r#"{"format":1,"registry_version":7,"next_id":5,"functions":[]}"#)
            .expect("empty snapshot is valid");
    assert_eq!(snap.registry_version, 7);
    assert_eq!(snap.next_id, 5);

    let _ = std::fs::remove_dir_all(&dir);
}
