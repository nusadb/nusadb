//! A `json` column may hold a document as the text it was given, in a row slot an earlier release
//! would misread, so a database that holds a durable table with a `json` column is in data format
//! 6 (7 when encrypted), which those releases refuse. These tests pin when the format is raised:
//! before such a table is created or given such a column, at the first open of a directory an
//! earlier release wrote with one, after a standby applies one, and in what a restore or an
//! encrypted copy publishes. A database without one, or with only temporary or `jsonb` ones,
//! keeps the format older releases open.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::crypt::MasterKey;
use nusadb_btree::format::{
    ENCRYPTED_FORMAT_VERSION, ENCRYPTED_JSON_TEXT_FORMAT_VERSION, PLAIN_FORMAT_VERSION,
    PLAIN_JSON_TEXT_FORMAT_VERSION, read_format,
};
use nusadb_btree::{BtreeEngine, OpenOptions, RecoveryTarget};
use nusadb_core::engine::{AlterOp, ColumnDef, TableDef};
use nusadb_core::{ColumnType, IsolationLevel, StorageEngine, TableId};

const RC: IsolationLevel = IsolationLevel::ReadCommitted;

fn def(schema: &str, name: &str, ty: ColumnType) -> TableDef {
    TableDef {
        schema: schema.to_owned(),
        name: name.to_owned(),
        columns: vec![ColumnDef {
            name: "v".to_owned(),
            ty,
            nullable: true,
        }],
    }
}

fn create(engine: &BtreeEngine, def: &TableDef) -> TableId {
    let txn = engine.begin(RC).unwrap();
    let table = engine.create_table(txn, def).unwrap();
    engine.insert(txn, table, b"row").unwrap();
    engine.commit(txn).unwrap();
    table
}

fn rows(engine: &BtreeEngine, name: &str) -> Vec<Vec<u8>> {
    let txn = engine.begin(RC).unwrap();
    let table = engine.lookup_table(name).unwrap().unwrap().id;
    let mut scan = engine.scan(txn, table).unwrap();
    let mut out = Vec::new();
    while let Some((_, tuple)) = scan.try_next().unwrap() {
        out.push(tuple.to_vec());
    }
    drop(scan);
    engine.commit(txn).unwrap();
    out
}

fn write_format(wal: &Path, version: u32) {
    let mut name = wal.as_os_str().to_owned();
    name.push(".format");
    std::fs::write(
        name,
        format!("nusadb data format {version}\nwritten by nusadb 0.1.0\n"),
    )
    .unwrap();
}

#[test]
fn a_durable_json_table_raises_the_format_before_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = BtreeEngine::open(&wal).unwrap();
    // `jsonb`, other types and temporary tables leave the format alone.
    create(&engine, &def("public", "b", ColumnType::Jsonb));
    create(&engine, &def("public", "x", ColumnType::Text));
    let txn = engine.begin(RC).unwrap();
    engine.create_temp_schema(txn, "nusadb_temp_1").unwrap();
    engine
        .create_table(txn, &def("nusadb_temp_1", "tj", ColumnType::Json))
        .unwrap();
    engine.commit(txn).unwrap();
    assert_eq!(read_format(&wal).unwrap(), Some(PLAIN_FORMAT_VERSION));
    // A durable json table raises it, and a rollback does not lower it again.
    let txn = engine.begin(RC).unwrap();
    engine
        .create_table(txn, &def("public", "j", ColumnType::Json))
        .unwrap();
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
    engine.rollback(txn).unwrap();
    drop(engine);
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(rows(&engine, "b"), vec![b"row".to_vec()]);
    drop(engine);
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
}

#[test]
fn adding_or_retyping_a_json_column_raises_the_format() {
    for op in [
        AlterOp::AddColumn(ColumnDef {
            name: "j".to_owned(),
            ty: ColumnType::Json,
            nullable: true,
        }),
        AlterOp::AlterColumnType {
            column: "v".to_owned(),
            ty: ColumnType::Json,
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        let engine = BtreeEngine::open(&wal).unwrap();
        let table = create(&engine, &def("public", "t", ColumnType::Text));
        let txn = engine.begin(RC).unwrap();
        engine
            .alter_table(
                txn,
                table,
                &AlterOp::AddColumn(ColumnDef {
                    name: "b".to_owned(),
                    ty: ColumnType::Jsonb,
                    nullable: true,
                }),
            )
            .unwrap();
        engine.commit(txn).unwrap();
        assert_eq!(read_format(&wal).unwrap(), Some(PLAIN_FORMAT_VERSION));
        let txn = engine.begin(RC).unwrap();
        engine.alter_table(txn, table, &op).unwrap();
        engine.commit(txn).unwrap();
        assert_eq!(
            read_format(&wal).unwrap(),
            Some(PLAIN_JSON_TEXT_FORMAT_VERSION),
            "{op:?}"
        );
    }
}

#[test]
fn a_directory_an_earlier_release_wrote_with_a_json_column_is_raised_at_its_first_open() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    {
        let engine = BtreeEngine::open(&wal).unwrap();
        create(&engine, &def("public", "j", ColumnType::Json));
        engine.checkpoint().unwrap();
        // One more committed row in the log, past the image.
        let txn = engine.begin(RC).unwrap();
        let table = engine.lookup_table("j").unwrap().unwrap().id;
        engine.insert(txn, table, b"logged").unwrap();
        engine.commit(txn).unwrap();
    }
    // What an earlier release leaves: the same files under format 2.
    write_format(&wal, PLAIN_FORMAT_VERSION);
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
    let mut got = rows(&engine, "j");
    got.sort();
    assert_eq!(got, vec![b"logged".to_vec(), b"row".to_vec()]);
}

#[test]
fn an_archive_and_a_restore_keep_the_raised_format() {
    let live = tempfile::tempdir().unwrap();
    let archive = tempfile::tempdir().unwrap();
    let wal = live.path().join("btree.wal");
    {
        let engine =
            BtreeEngine::open_with_archive(&wal, Some(archive.path().to_path_buf())).unwrap();
        engine.checkpoint().unwrap();
        create(&engine, &def("public", "j", ColumnType::Json));
        engine.checkpoint().unwrap();
    }
    let stamp = std::fs::read_to_string(archive.path().join("format")).unwrap();
    assert!(
        stamp.starts_with(&format!(
            "nusadb data format {PLAIN_JSON_TEXT_FORMAT_VERSION}\n"
        )),
        "{stamp}"
    );
    let restored = tempfile::tempdir().unwrap();
    let restored_wal = restored.path().join("btree.wal");
    BtreeEngine::restore_from_archive(archive.path(), RecoveryTarget::Latest, &restored_wal, None)
        .unwrap();
    let engine = BtreeEngine::open(&restored_wal).unwrap();
    assert_eq!(rows(&engine, "j"), vec![b"row".to_vec()]);
    drop(engine);
    assert_eq!(
        read_format(&restored_wal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
}

#[test]
fn a_standby_raises_its_format_when_the_primary_creates_a_json_table() {
    let dir = tempfile::tempdir().unwrap();
    let archive = tempfile::tempdir().unwrap();
    let primary = BtreeEngine::open_with_archive(
        dir.path().join("btree.wal"),
        Some(archive.path().to_path_buf()),
    )
    .unwrap();
    create(&primary, &def("public", "x", ColumnType::Text));
    primary.checkpoint().unwrap();
    let sdir = tempfile::tempdir().unwrap();
    let swal = sdir.path().join("btree.wal");
    nusadb_btree::seed_standby(archive.path(), &swal).unwrap();
    let standby = BtreeEngine::open_standby(&swal).unwrap();
    assert_eq!(read_format(&swal).unwrap(), Some(PLAIN_FORMAT_VERSION));
    create(&primary, &def("public", "j", ColumnType::Json));
    primary.checkpoint().unwrap();
    let applied = standby.wal_last_lsn().unwrap().unwrap();
    for (_, path) in nusadb_btree::shipped_segments_after(archive.path(), applied).unwrap() {
        let bytes = std::fs::read(path).unwrap();
        standby
            .apply_shipped_segment(&bytes, std::time::Duration::from_secs(5))
            .unwrap();
    }
    assert_eq!(rows(&standby, "j"), vec![b"row".to_vec()]);
    assert_eq!(
        read_format(&swal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
}

#[test]
fn an_encrypted_database_and_its_copy_take_format_7() {
    let key = Arc::new(MasterKey::from_text(&"ab".repeat(32)).unwrap());
    let options = || OpenOptions {
        master_key: Some(Arc::clone(&key)),
        ..OpenOptions::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    {
        let engine = BtreeEngine::open_with(&wal, options()).unwrap();
        create(&engine, &def("public", "x", ColumnType::Text));
        assert_eq!(read_format(&wal).unwrap(), Some(ENCRYPTED_FORMAT_VERSION));
        create(&engine, &def("public", "j", ColumnType::Json));
        assert_eq!(
            read_format(&wal).unwrap(),
            Some(ENCRYPTED_JSON_TEXT_FORMAT_VERSION)
        );
    }
    let out = dir.path().join("copy").join("btree.wal");
    BtreeEngine::copy_encrypted(&wal, Some(&key), &out, &key).unwrap();
    assert_eq!(
        read_format(&out).unwrap(),
        Some(ENCRYPTED_JSON_TEXT_FORMAT_VERSION)
    );
    let engine = BtreeEngine::open_with(&out, options()).unwrap();
    assert_eq!(rows(&engine, "j"), vec![b"row".to_vec()]);
}
