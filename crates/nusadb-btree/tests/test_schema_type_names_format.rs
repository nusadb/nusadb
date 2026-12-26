//! The SQL catalogs of a database may file types, domains and materialized views in schemas other
//! than the default one, and record the schema each type name of a view or policy was bound to.
//! An earlier release would misread those catalogs, so the SQL layer creates the table
//! `nusadb_schema_type_names` before it first writes them, and a database holding that table is in
//! data format 8 (9 when encrypted), which those releases refuse. These tests pin when the format
//! is raised: before the table is created, at the first open of a directory that holds it, after a
//! standby applies it, and in what a restore or an encrypted copy publishes. A database without
//! it, or with a temporary table of that name, keeps its format.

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
    ENCRYPTED_FORMAT_VERSION, ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION, PLAIN_FORMAT_VERSION,
    PLAIN_JSON_TEXT_FORMAT_VERSION, PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION, read_format,
};
use nusadb_btree::{BtreeEngine, OpenOptions, RecoveryTarget};
use nusadb_core::engine::{ColumnDef, SCHEMA_TYPE_NAMES_CATALOG, TableDef};
use nusadb_core::{ColumnType, IsolationLevel, StorageEngine};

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

fn marker() -> TableDef {
    TableDef {
        schema: "public".to_owned(),
        name: SCHEMA_TYPE_NAMES_CATALOG.to_owned(),
        columns: Vec::new(),
    }
}

fn create(engine: &BtreeEngine, def: &TableDef) {
    let txn = engine.begin(RC).unwrap();
    engine.create_table(txn, def).unwrap();
    engine.commit(txn).unwrap();
}

fn holds(engine: &BtreeEngine, name: &str) -> bool {
    engine.lookup_table(name).unwrap().is_some()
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
fn the_marker_table_raises_the_format_before_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = BtreeEngine::open(&wal).unwrap();
    // Other tables, the name in another schema and a temporary table leave the format alone.
    create(&engine, &def("public", "x", ColumnType::Text));
    let txn = engine.begin(RC).unwrap();
    engine.create_schema(txn, "app").unwrap();
    engine
        .create_table(
            txn,
            &def("app", SCHEMA_TYPE_NAMES_CATALOG, ColumnType::Text),
        )
        .unwrap();
    engine.create_temp_schema(txn, "nusadb_temp_1").unwrap();
    engine
        .create_table(
            txn,
            &def("nusadb_temp_1", SCHEMA_TYPE_NAMES_CATALOG, ColumnType::Text),
        )
        .unwrap();
    engine.commit(txn).unwrap();
    assert_eq!(read_format(&wal).unwrap(), Some(PLAIN_FORMAT_VERSION));
    // The marker raises it, and a rollback does not lower it again.
    let txn = engine.begin(RC).unwrap();
    engine.create_table(txn, &marker()).unwrap();
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
    engine.rollback(txn).unwrap();
    drop(engine);
    let engine = BtreeEngine::open(&wal).unwrap();
    assert!(holds(&engine, "x"));
    drop(engine);
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
}

#[test]
fn a_json_database_is_raised_past_its_format() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = BtreeEngine::open(&wal).unwrap();
    create(&engine, &def("public", "j", ColumnType::Json));
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
    );
    create(&engine, &marker());
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
    // A json table made afterwards keeps format 8, which allows json kept as text.
    create(&engine, &def("public", "j2", ColumnType::Json));
    drop(engine);
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
}

#[test]
fn a_directory_holding_the_marker_is_raised_at_its_first_open() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    {
        let engine = BtreeEngine::open(&wal).unwrap();
        create(&engine, &def("public", "x", ColumnType::Text));
        engine.checkpoint().unwrap();
        // The marker only in the log, past the image.
        create(&engine, &marker());
    }
    write_format(&wal, PLAIN_FORMAT_VERSION);
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
    assert!(holds(&engine, SCHEMA_TYPE_NAMES_CATALOG));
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
        create(&engine, &marker());
        engine.checkpoint().unwrap();
    }
    let stamp = std::fs::read_to_string(archive.path().join("format")).unwrap();
    assert!(
        stamp.starts_with(&format!(
            "nusadb data format {PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION}\n"
        )),
        "{stamp}"
    );
    let restored = tempfile::tempdir().unwrap();
    let restored_wal = restored.path().join("btree.wal");
    BtreeEngine::restore_from_archive(archive.path(), RecoveryTarget::Latest, &restored_wal, None)
        .unwrap();
    let engine = BtreeEngine::open(&restored_wal).unwrap();
    assert!(holds(&engine, SCHEMA_TYPE_NAMES_CATALOG));
    drop(engine);
    assert_eq!(
        read_format(&restored_wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
}

#[test]
fn a_standby_raises_its_format_when_the_primary_creates_the_marker() {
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
    create(&primary, &marker());
    primary.checkpoint().unwrap();
    let applied = standby.wal_last_lsn().unwrap().unwrap();
    for (_, path) in nusadb_btree::shipped_segments_after(archive.path(), applied).unwrap() {
        let bytes = std::fs::read(path).unwrap();
        standby
            .apply_shipped_segment(&bytes, std::time::Duration::from_secs(5))
            .unwrap();
    }
    assert!(holds(&standby, SCHEMA_TYPE_NAMES_CATALOG));
    assert_eq!(
        read_format(&swal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
}

#[test]
fn an_encrypted_database_and_its_copy_take_format_9() {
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
        create(&engine, &marker());
        assert_eq!(
            read_format(&wal).unwrap(),
            Some(ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
        );
    }
    let out = dir.path().join("copy").join("btree.wal");
    BtreeEngine::copy_encrypted(&wal, Some(&key), &out, &key).unwrap();
    assert_eq!(
        read_format(&out).unwrap(),
        Some(ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
    let engine = BtreeEngine::open_with(&out, options()).unwrap();
    assert!(holds(&engine, SCHEMA_TYPE_NAMES_CATALOG));
}
