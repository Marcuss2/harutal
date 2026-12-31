//! Hidden external grading suite for the 5-turn `lsm_wal` benchmark.
//!
//! Copied into `<workspace>/tests/hidden_grading.rs` only after Turn 5 completes.
//! Pure Rust `std` only; tests solely the documented public API contract.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use lsm_wal::{Db, Error, Options, Snapshot, Stats, WriteBatch};

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

struct TempDbDir {
    path: PathBuf,
}

impl TempDbDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("lsm-wal-grade-{label}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp db dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDbDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn find_files_with_ext(root: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some(ext) {
                out.push(path);
            }
        } else if path.is_dir()
            && let Ok(sub_entries) = fs::read_dir(&path)
        {
            // Check direct subdirectories as documented.
            for sub in sub_entries.flatten() {
                let sub_path = sub.path();
                if sub_path.is_file()
                    && sub_path.extension().and_then(|e| e.to_str()) == Some(ext)
                {
                    out.push(sub_path);
                }
            }
        }
    }
    out.sort();
    out
}

fn small_opts() -> Options {
    Options {
        memtable_max_bytes: 16 * 1024,
        block_size_bytes: 1024,
        l0_compaction_trigger: 3,
        level_size_multiplier: 3,
        l1_max_bytes: 24 * 1024,
        sync_writes: false,
        verify_checksums: true,
        paranoid_recovery: false,
    }
}

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn gen_bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.gen_range(max_len + 1);
        (0..len).map(|_| (self.next_u64() & 0xff) as u8).collect()
    }
}

fn model_scan(
    model: &BTreeMap<Vec<u8>, Vec<u8>>,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let start_owned = match start {
        Bound::Included(b) => Bound::Included(b.to_vec()),
        Bound::Excluded(b) => Bound::Excluded(b.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    };
    let end_owned = match end {
        Bound::Included(b) => Bound::Included(b.to_vec()),
        Bound::Excluded(b) => Bound::Excluded(b.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    };
    let reversed = match (&start_owned, &end_owned) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a >= b,
        _ => false,
    };
    if reversed {
        return Vec::new();
    }
    model
        .range((start_owned, end_owned))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn t01_empty_and_binary_keys_values_and_large_payload() {
    let dir = TempDbDir::new("t01");
    let big_val = vec![0xABu8; 1024 * 1024]; // exact 1 MiB limit
    let nul_key = b"\x00a\x00\xffb".to_vec();
    let nul_val = b"\xff\x00\x00\xfe".to_vec();

    {
        let db = Db::open(dir.path(), small_opts()).expect("open db");
        // Empty key and empty value are valid and distinct from tombstones.
        db.put(b"", b"").expect("put empty->empty");
        assert_eq!(db.get(b"").expect("get empty"), Some(Vec::new()));
        db.put(b"empty_val", b"").expect("put empty_val");
        assert_eq!(db.get(b"empty_val").expect("get empty_val"), Some(Vec::new()));
        db.put(&nul_key, &nul_val).expect("put binary");
        db.put(b"big", &big_val).expect("put 1 MiB");

        // Oversized payload must be rejected.
        let too_big = vec![1u8; 1024 * 1024 + 1];
        assert!(matches!(
            db.put(b"too_big", &too_big),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            db.put(&too_big, b"v"),
            Err(Error::InvalidArgument(_))
        ));

        db.flush().expect("flush");
        assert_eq!(db.get(b"").expect("get empty after flush"), Some(Vec::new()));
        assert_eq!(db.get(&nul_key).expect("get binary after flush"), Some(nul_val.clone()));
        assert_eq!(db.get(b"big").expect("get 1 MiB after flush"), Some(big_val.clone()));

        db.delete(b"").expect("delete empty key");
        assert_eq!(db.get(b"").expect("get deleted empty"), None);
        assert_eq!(db.get(b"empty_val").expect("get empty_val still live"), Some(Vec::new()));
        db.close().expect("close");
    }

    let db = Db::open(dir.path(), small_opts()).expect("reopen");
    assert_eq!(db.get(b"").expect("reopen deleted empty"), None);
    assert_eq!(db.get(b"empty_val").expect("reopen empty_val"), Some(Vec::new()));
    assert_eq!(db.get(&nul_key).expect("reopen binary"), Some(nul_val));
    assert_eq!(db.get(b"big").expect("reopen 1 MiB"), Some(big_val));
    db.close().expect("close reopened");
}

#[test]
fn t02_exclusive_directory_lock_and_reopen() {
    let dir = TempDbDir::new("t02");
    let db1 = Db::open(dir.path(), small_opts()).expect("first open");
    assert!(
        dir.path().join("LOCK").exists(),
        "expected LOCK file in database directory"
    );
    assert!(
        Db::open(dir.path(), small_opts()).is_err(),
        "second concurrent open must fail while LOCK is held"
    );
    db1.put(b"k", b"v").expect("put");
    drop(db1);

    let db2 = Db::open(dir.path(), small_opts()).expect("open after drop");
    assert_eq!(db2.get(b"k").expect("get"), Some(b"v".to_vec()));
    db2.close().expect("close");

    let db3 = Db::open(dir.path(), small_opts()).expect("open after close");
    assert_eq!(db3.get(b"k").expect("get"), Some(b"v".to_vec()));
    db3.close().expect("close");
}

#[test]
fn t03_wal_recovery_torn_tail_and_paranoid_mode() {
    let dir = TempDbDir::new("t03");
    {
        let mut opts = small_opts();
        opts.memtable_max_bytes = 1024 * 1024; // keep records unflushed in WAL
        opts.sync_writes = true;
        let db = Db::open(dir.path(), opts).expect("open");
        db.put(b"a", b"1").expect("put a");
        db.put(b"b", b"2").expect("put b");
        db.delete(b"a").expect("del a");
        // Drop without flush() or close() to simulate crash with unflushed WAL.
    }

    let wal_files = find_files_with_ext(dir.path(), "wal");
    assert!(
        !wal_files.is_empty(),
        "expected at least one *.wal file in {:?}",
        dir.path()
    );
    let largest_wal = wal_files
        .iter()
        .max_by_key(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0))
        .expect("largest wal");

    // Append torn trailing bytes.
    let mut wal = OpenOptions::new()
        .append(true)
        .open(largest_wal)
        .expect("open wal");
    wal.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03])
        .expect("append torn tail");
    wal.sync_all().expect("sync torn tail");
    drop(wal);

    // Paranoid mode must reject torn tail with Error::Corrupt without truncating it.
    let mut paranoid = small_opts();
    paranoid.paranoid_recovery = true;
    paranoid.memtable_max_bytes = 1024 * 1024;
    assert!(
        matches!(Db::open(dir.path(), paranoid), Err(Error::Corrupt { .. })),
        "paranoid_recovery=true must fail on torn WAL tail"
    );

    // Non-paranoid mode truncates torn tail and recovers committed records.
    let mut lenient = small_opts();
    lenient.paranoid_recovery = false;
    lenient.memtable_max_bytes = 1024 * 1024;
    let db = Db::open(dir.path(), lenient).expect("lenient recovery");
    let stats: Stats = db.stats();
    assert!(
        stats.recovered_wal_records >= 3,
        "expected recovered_wal_records >= 3, got {}",
        stats.recovered_wal_records
    );
    assert!(
        stats.truncated_wal_bytes >= 7,
        "expected truncated_wal_bytes >= 7, got {}",
        stats.truncated_wal_bytes
    );
    assert_eq!(db.get(b"a").expect("get a"), None);
    assert_eq!(db.get(b"b").expect("get b"), Some(b"2".to_vec()));
    db.close().expect("close");

    // Mid-WAL bit-flip must return Error::Corrupt even with paranoid_recovery = false.
    let mid_dir = TempDbDir::new("t03-mid-corrupt");
    {
        let mut opts = small_opts();
        opts.memtable_max_bytes = 1024 * 1024;
        opts.sync_writes = true;
        let db = Db::open(mid_dir.path(), opts).expect("open mid");
        db.put(b"k1", &[b'a'; 64]).expect("put k1");
        db.put(b"k2", &[b'b'; 64]).expect("put k2");
        db.put(b"k3", &[b'c'; 64]).expect("put k3");
        // Drop without flush/close so all 3 frames sit in the active WAL.
    }
    let mid_wals = find_files_with_ext(mid_dir.path(), "wal");
    assert_eq!(
        mid_wals.len(),
        1,
        "expected exactly one active *.wal file, found {mid_wals:?}"
    );
    let mid_wal = &mid_wals[0];
    let mid_len = fs::metadata(mid_wal).expect("mid wal metadata").len();
    assert!(mid_len > 32, "expected non-trivial WAL, got {mid_len} bytes");
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(mid_wal)
        .expect("open mid wal");
    let pos = mid_len / 3;
    let mut byte = [0u8; 1];
    f.seek(SeekFrom::Start(pos)).expect("seek mid wal");
    f.read_exact(&mut byte).expect("read mid wal");
    byte[0] ^= 0xFF;
    f.seek(SeekFrom::Start(pos)).expect("seek back mid wal");
    f.write_all(&byte).expect("write flipped mid wal byte");
    f.sync_all().expect("sync mid wal");
    drop(f);

    let mut mid_opts = small_opts();
    mid_opts.paranoid_recovery = false;
    mid_opts.verify_checksums = true;
    mid_opts.memtable_max_bytes = 1024 * 1024;
    let mid_open = Db::open(mid_dir.path(), mid_opts);
    assert!(
        matches!(mid_open, Err(Error::Corrupt { .. })),
        "mid-WAL bit-flip must fail with Error::Corrupt even when paranoid_recovery=false, got {}",
        match &mid_open {
            Ok(_) => "Ok(Db)".to_owned(),
            Err(e) => format!("{e:?}"),
        }
    );
}

#[test]
fn t04_sstable_checksum_corruption_detected() {
    let dir = TempDbDir::new("t04");
    {
        let db = Db::open(dir.path(), small_opts()).expect("open");
        for i in 0..200u32 {
            let k = format!("key-{i:04}");
            let v = format!("value-{i:04}-{}", "x".repeat(120));
            db.put(k.as_bytes(), v.as_bytes()).expect("put");
        }
        db.flush().expect("flush");
        db.close().expect("close");
    }

    let sst_files = find_files_with_ext(dir.path(), "sst");
    assert!(
        !sst_files.is_empty(),
        "expected at least one *.sst file after flush"
    );
    for target in &sst_files {
        let len = fs::metadata(target).expect("sst metadata").len();
        assert!(len > 16, "sst file unexpectedly tiny: {len}");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(target)
            .expect("open sst for corruption");
        let pos = len / 2;
        let mut byte = [0u8; 1];
        file.seek(SeekFrom::Start(pos)).expect("seek");
        file.read_exact(&mut byte).expect("read");
        byte[0] ^= 0xFF;
        file.seek(SeekFrom::Start(pos)).expect("seek back");
        file.write_all(&byte).expect("write flipped byte");
        file.sync_all().expect("sync sst");
    }

    let mut opts = small_opts();
    opts.verify_checksums = true;
    let open_or_read: Result<(), Error> = match Db::open(dir.path(), opts) {
        Err(err) => Err(err),
        Ok(db) => {
            let scan_res = db.scan(Bound::Unbounded, Bound::Unbounded).map(|_| ());
            let close_res = db.close();
            scan_res.and(close_res)
        }
    };
    assert!(
        matches!(open_or_read, Err(Error::Corrupt { .. })),
        "expected Error::Corrupt on bit-flipped SSTable, got {open_or_read:?}"
    );
}

#[test]
fn t05_multilevel_compaction_and_scan_bounds() {
    let dir = TempDbDir::new("t05");
    let mut opts = small_opts();
    opts.memtable_max_bytes = 4096;
    opts.l0_compaction_trigger = 2;
    opts.level_size_multiplier = 2;
    opts.l1_max_bytes = 12 * 1024;
    let db = Db::open(dir.path(), opts.clone()).expect("open");

    let mut model = BTreeMap::new();
    let payload = vec![b'p'; 200];
    for round in 0..8u32 {
        for i in 0..60u32 {
            let k = format!("k-{i:04}").into_bytes();
            if round % 2 == 1 && i % 3 == 0 {
                db.delete(&k).expect("delete");
                model.remove(&k);
            } else {
                let mut v = format!("r{round}-").into_bytes();
                v.extend_from_slice(&payload);
                db.put(&k, &v).expect("put");
                model.insert(k, v);
            }
        }
        db.flush().expect("flush");
    }
    db.compact().expect("compact");
    let st = db.stats();
    assert!(
        st.total_compactions > 0,
        "expected compactions > 0, got {}",
        st.total_compactions
    );
    assert!(
        st.level_file_counts.len() >= 2
            && st.level_file_counts.iter().skip(1).any(|&c| c > 0),
        "expected files compacted past L0, got {:?}",
        st.level_file_counts
    );

    // Verify exact scan across all Bound combinations including empty and reversed.
    type ScanRange<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);
    let bounds: Vec<ScanRange<'_>> = vec![
        (Bound::Unbounded, Bound::Unbounded),
        (Bound::Included(b"k-0005"), Bound::Included(b"k-0020")),
        (Bound::Included(b"k-0005"), Bound::Excluded(b"k-0020")),
        (Bound::Excluded(b"k-0005"), Bound::Included(b"k-0020")),
        (Bound::Excluded(b"k-0005"), Bound::Excluded(b"k-0020")),
        (Bound::Unbounded, Bound::Excluded(b"k-0010")),
        (Bound::Excluded(b"k-0050"), Bound::Unbounded),
        (Bound::Excluded(b"k-0010"), Bound::Excluded(b"k-0010")),
        (Bound::Included(b"k-0040"), Bound::Included(b"k-0010")),
    ];
    for (s, e) in bounds {
        let got = db.scan(s, e).expect("scan");
        let want = model_scan(&model, s, e);
        assert_eq!(got, want, "scan mismatch for ({s:?}, {e:?})");
    }

    db.close().expect("close");
    let reopened = Db::open(dir.path(), opts).expect("reopen");
    assert_eq!(
        reopened
            .scan(Bound::Unbounded, Bound::Unbounded)
            .expect("scan after reopen"),
        model_scan(&model, Bound::Unbounded, Bound::Unbounded)
    );
    reopened.close().expect("close");
}

#[test]
fn t06_write_batch_atomicity_and_duplicate_keys() {
    let dir = TempDbDir::new("t06");
    let db = Db::open(dir.path(), small_opts()).expect("open");

    let mut empty = WriteBatch::new();
    assert!(empty.is_empty());
    empty.put(b"tmp", b"1");
    assert_eq!(empty.len(), 1);
    empty.clear();
    assert!(empty.is_empty());
    db.write_batch(empty).expect("empty batch is no-op");

    let mut batch = WriteBatch::new();
    batch.put(b"dup1", b"first");
    batch.put(b"dup1", b"second");
    batch.put(b"dup2", b"alive");
    batch.delete(b"dup2");
    batch.delete(b"dup3");
    batch.put(b"dup3", b"resurrected");
    batch.put(b"", b"empty-batch-val");
    assert_eq!(batch.len(), 7);
    db.write_batch(batch).expect("write batch");

    assert_eq!(db.get(b"dup1").expect("dup1"), Some(b"second".to_vec()));
    assert_eq!(db.get(b"dup2").expect("dup2"), None);
    assert_eq!(db.get(b"dup3").expect("dup3"), Some(b"resurrected".to_vec()));
    assert_eq!(db.get(b"").expect("empty"), Some(b"empty-batch-val".to_vec()));

    // Oversized operation in batch must reject atomically without partial application.
    let mut bad = WriteBatch::new();
    bad.put(b"must_not_exist", b"val");
    bad.put(b"too_big", vec![0u8; 1024 * 1024 + 1]);
    assert!(matches!(db.write_batch(bad), Err(Error::InvalidArgument(_))));
    assert_eq!(db.get(b"must_not_exist").expect("atomic reject"), None);

    // Drop without flush/close to verify batch survives WAL recovery.
    drop(db);
    let reopened = Db::open(dir.path(), small_opts()).expect("reopen");
    assert_eq!(reopened.get(b"dup1").expect("dup1"), Some(b"second".to_vec()));
    assert_eq!(reopened.get(b"dup2").expect("dup2"), None);
    assert_eq!(
        reopened.get(b"dup3").expect("dup3"),
        Some(b"resurrected".to_vec())
    );
    assert_eq!(
        reopened.get(b"").expect("empty"),
        Some(b"empty-batch-val".to_vec())
    );
    reopened.close().expect("close");

    // Torn WriteBatch WAL frame: batch 1 survives completely, partial batch 2 is discarded.
    let torn_dir = TempDbDir::new("t06-torn-batch");
    let len_after_batch1: u64;
    let len_after_batch2: u64;
    {
        let mut opts = small_opts();
        opts.memtable_max_bytes = 1024 * 1024;
        opts.sync_writes = true;
        let db = Db::open(torn_dir.path(), opts).expect("open torn batch");
        let mut b1 = WriteBatch::new();
        b1.put(b"b1-a", b"ok-a");
        b1.put(b"b1-b", b"ok-b");
        db.write_batch(b1).expect("batch 1");
        let wals = find_files_with_ext(torn_dir.path(), "wal");
        assert_eq!(wals.len(), 1, "expected single active *.wal after batch 1");
        len_after_batch1 = fs::metadata(&wals[0]).expect("wal len 1").len();

        let mut b2 = WriteBatch::new();
        for i in 0..8u32 {
            b2.put(format!("b2-{i:02}"), vec![b'X'; 64]);
        }
        db.write_batch(b2).expect("batch 2");
        len_after_batch2 = fs::metadata(&wals[0]).expect("wal len 2").len();
        assert!(
            len_after_batch2 > len_after_batch1 + 16,
            "expected batch 2 to extend WAL ({len_after_batch1} -> {len_after_batch2})"
        );
        // Drop without flush/close so both batch frames remain in WAL.
    }
    let torn_wals = find_files_with_ext(torn_dir.path(), "wal");
    assert_eq!(torn_wals.len(), 1, "expected single active *.wal");
    let truncate_to = len_after_batch1 + (len_after_batch2 - len_after_batch1) / 2;
    let torn_file = OpenOptions::new()
        .write(true)
        .open(&torn_wals[0])
        .expect("open torn wal");
    torn_file.set_len(truncate_to).expect("truncate batch 2");
    torn_file.sync_all().expect("sync truncated wal");
    drop(torn_file);

    let mut torn_opts = small_opts();
    torn_opts.memtable_max_bytes = 1024 * 1024;
    torn_opts.paranoid_recovery = false;
    let recovered = Db::open(torn_dir.path(), torn_opts).expect("recover after torn batch");
    assert_eq!(recovered.get(b"b1-a").expect("b1-a"), Some(b"ok-a".to_vec()));
    assert_eq!(recovered.get(b"b1-b").expect("b1-b"), Some(b"ok-b".to_vec()));
    for i in 0..8u32 {
        assert_eq!(
            recovered.get(format!("b2-{i:02}").as_bytes()).expect("b2 absent"),
            None,
            "partial batch 2 key b2-{i:02} must not be visible"
        );
    }
    assert_eq!(
        recovered.stats().recovered_wal_records,
        1,
        "expected exactly 1 replayed WAL frame for batch 1"
    );
    assert!(
        recovered.stats().truncated_wal_bytes > 0,
        "expected truncated_wal_bytes > 0 for torn batch 2"
    );
    recovered.close().expect("close recovered");
}

#[test]
fn t07_mvcc_snapshot_isolation_and_tombstone_gc() {
    let dir = TempDbDir::new("t07");
    let mut opts = small_opts();
    opts.memtable_max_bytes = 8 * 1024;
    opts.l0_compaction_trigger = 2;
    let db = Db::open(dir.path(), opts).expect("open");

    let big = vec![b'z'; 512];
    for i in 0..80u32 {
        db.put(format!("k-{i:03}").as_bytes(), &big).expect("seed put");
    }
    db.flush().expect("seed flush");
    assert_eq!(db.stats().active_snapshots, 0);

    let snap1 = db.snapshot();
    assert_eq!(db.stats().active_snapshots, 1);
    let snap1_clone = snap1.clone();
    assert_eq!(db.stats().active_snapshots, 2);

    // Overwrite and delete every seeded key, then flush and compact while snap1 lives.
    for i in 0..80u32 {
        let k = format!("k-{i:03}");
        if i % 2 == 0 {
            db.delete(k.as_bytes()).expect("delete");
        } else {
            db.put(k.as_bytes(), b"new").expect("overwrite");
        }
    }
    db.flush().expect("flush after mutations");
    db.compact().expect("compact with live snapshot");

    // Live snapshots must still see original seeded state intact.
    assert_eq!(snap1.get(b"k-000").expect("snap1 k-000"), Some(big.clone()));
    assert_eq!(
        snap1_clone.get(b"k-001").expect("snap1_clone k-001"),
        Some(big.clone())
    );
    assert_eq!(
        snap1.scan(Bound::Unbounded, Bound::Unbounded).expect("snap1 scan").len(),
        80
    );
    // Live db sees latest mutations.
    assert_eq!(db.get(b"k-000").expect("db k-000"), None);
    assert_eq!(db.get(b"k-001").expect("db k-001"), Some(b"new".to_vec()));

    let bytes_with_snap: u64 = db.stats().level_bytes.iter().sum();

    drop(snap1);
    assert_eq!(db.stats().active_snapshots, 1);
    drop(snap1_clone);
    assert_eq!(db.stats().active_snapshots, 0);

    // Now compaction can reclaim old 512-byte versions and bottom-level tombstones.
    db.compact().expect("compact after dropping snapshots");
    let bytes_after_gc: u64 = db.stats().level_bytes.iter().sum();
    assert!(
        bytes_after_gc < bytes_with_snap,
        "expected compaction after snapshot drop to reclaim bytes ({bytes_after_gc} < {bytes_with_snap})"
    );
    assert_eq!(
        db.scan(Bound::Unbounded, Bound::Unbounded).expect("db scan").len(),
        40
    );

    // Snapshot reads after Db::close() must return Err(Error::Closed).
    let snap_before_close = db.snapshot();
    db.close().expect("close");
    assert!(
        matches!(snap_before_close.get(b"k-001"), Err(Error::Closed)),
        "expected Err(Error::Closed) from Snapshot::get after Db::close()"
    );
}

#[test]
fn t08_concurrent_arc_db_readers_writers_snapshots_and_compaction() {
    assert_send_sync::<Db>();
    assert_send_sync::<Snapshot>();

    let dir = TempDbDir::new("t08");
    let db = Arc::new(Db::open(dir.path(), small_opts()).expect("open"));

    let mut handles = Vec::new();
    // 3 writer threads with disjoint prefixes so final state is exact and deterministic.
    for t in 0..3u32 {
        let db = Arc::clone(&db);
        handles.push(thread::spawn(move || {
            for i in 0..80u32 {
                let k = format!("t{t}-{i:03}");
                let v = format!("v{t}-{i:03}");
                if i % 5 == 0 {
                    let mut b = WriteBatch::new();
                    b.put(k.into_bytes(), v.into_bytes());
                    db.write_batch(b).expect("concurrent batch");
                } else {
                    db.put(k.as_bytes(), v.as_bytes()).expect("concurrent put");
                }
            }
        }));
    }
    // 2 reader/snapshot threads.
    for _ in 0..2 {
        let db = Arc::clone(&db);
        handles.push(thread::spawn(move || {
            for _ in 0..40 {
                let snap = db.snapshot();
                let before = snap.scan(Bound::Unbounded, Bound::Unbounded).expect("snap scan");
                let after = snap.scan(Bound::Unbounded, Bound::Unbounded).expect("snap rescan");
                assert_eq!(before, after, "snapshot read must stay stable");
                let moved = snap.clone();
                drop(snap);
                assert_eq!(
                    moved.scan(Bound::Unbounded, Bound::Unbounded).expect("clone scan"),
                    before
                );
            }
        }));
    }
    // 1 flusher/compactor thread.
    {
        let db = Arc::clone(&db);
        handles.push(thread::spawn(move || {
            for _ in 0..10 {
                db.flush().expect("concurrent flush");
                db.compact().expect("concurrent compact");
            }
        }));
    }

    for h in handles {
        h.join().expect("thread join");
    }

    assert_eq!(db.stats().active_snapshots, 0);
    for t in 0..3u32 {
        for i in 0..80u32 {
            let k = format!("t{t}-{i:03}");
            let v = format!("v{t}-{i:03}");
            assert_eq!(db.get(k.as_bytes()).expect("final get"), Some(v.into_bytes()));
        }
    }
    match Arc::try_unwrap(db) {
        Ok(owned) => owned.close().expect("close"),
        Err(_) => panic!("expected sole Arc owner"),
    }
}

#[test]
fn t09_seeded_differential_oracle_with_restarts() {
    let dir = TempDbDir::new("t09");
    let mut opts = small_opts();
    opts.memtable_max_bytes = 6 * 1024;
    opts.l0_compaction_trigger = 2;
    opts.l1_max_bytes = 16 * 1024;

    let mut rng = Rng(0xC0FF_EE42_9E37_79B9);
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut db = Some(Db::open(dir.path(), opts.clone()).expect("open"));
    type TrackedSnap = (Snapshot, BTreeMap<Vec<u8>, Vec<u8>>);
    let mut snaps: Vec<TrackedSnap> = Vec::new();

    for step in 0..1500u32 {
        let d = db.as_ref().expect("db open");
        match rng.gen_range(100) {
            0..=39 => {
                let k = if rng.gen_range(12) == 0 {
                    Vec::new()
                } else {
                    rng.gen_bytes(6)
                };
                let v = if rng.gen_range(10) == 0 {
                    Vec::new()
                } else {
                    rng.gen_bytes(48)
                };
                d.put(&k, &v).expect("put");
                model.insert(k, v);
            }
            40..=54 => {
                let k = if rng.gen_range(12) == 0 {
                    Vec::new()
                } else {
                    rng.gen_bytes(6)
                };
                d.delete(&k).expect("delete");
                model.remove(&k);
            }
            55..=69 => {
                let ops = 1 + rng.gen_range(5);
                let mut batch = WriteBatch::new();
                for _ in 0..ops {
                    let k = rng.gen_bytes(4);
                    if rng.gen_range(3) == 0 {
                        batch.delete(k.clone());
                        model.remove(&k);
                    } else {
                        let v = rng.gen_bytes(32);
                        batch.put(k.clone(), v.clone());
                        model.insert(k, v);
                    }
                }
                d.write_batch(batch).expect("write_batch");
            }
            70..=79 => {
                let k = rng.gen_bytes(6);
                assert_eq!(d.get(&k).expect("get"), model.get(&k).cloned(), "step {step}");
            }
            80..=85 => {
                let a = rng.gen_bytes(4);
                let b = rng.gen_bytes(4);
                let s = if rng.gen_range(2) == 0 {
                    Bound::Included(a.as_slice())
                } else {
                    Bound::Excluded(a.as_slice())
                };
                let e = if rng.gen_range(2) == 0 {
                    Bound::Included(b.as_slice())
                } else {
                    Bound::Excluded(b.as_slice())
                };
                assert_eq!(d.scan(s, e).expect("scan"), model_scan(&model, s, e), "step {step}");
            }
            86..=89 => {
                if snaps.len() < 4 {
                    snaps.push((d.snapshot(), model.clone()));
                } else {
                    let idx = rng.gen_range(snaps.len());
                    let (snap, expected) = snaps.swap_remove(idx);
                    assert_eq!(
                        snap.scan(Bound::Unbounded, Bound::Unbounded).expect("snap verify"),
                        model_scan(&expected, Bound::Unbounded, Bound::Unbounded),
                        "snapshot mismatch at step {step}"
                    );
                }
            }
            90..=93 => d.flush().expect("flush"),
            94..=96 => d.compact().expect("compact"),
            _ => {
                // Drop snapshots before reopening, then verify full durability across restart.
                for (snap, expected) in snaps.drain(..) {
                    assert_eq!(
                        snap.scan(Bound::Unbounded, Bound::Unbounded).expect("snap before restart"),
                        model_scan(&expected, Bound::Unbounded, Bound::Unbounded)
                    );
                }
                let handle = db.take().expect("take db");
                if rng.gen_range(2) == 0 {
                    handle.close().expect("close");
                } else {
                    drop(handle); // simulate ungraceful restart
                }
                db = Some(Db::open(dir.path(), opts.clone()).expect("reopen"));
            }
        }
    }

    for (snap, expected) in snaps.drain(..) {
        assert_eq!(
            snap.scan(Bound::Unbounded, Bound::Unbounded).expect("final snap"),
            model_scan(&expected, Bound::Unbounded, Bound::Unbounded)
        );
    }
    let final_db = db.take().expect("final db");
    assert_eq!(
        final_db.scan(Bound::Unbounded, Bound::Unbounded).expect("final scan"),
        model_scan(&model, Bound::Unbounded, Bound::Unbounded)
    );
    final_db.close().expect("final close");
}
