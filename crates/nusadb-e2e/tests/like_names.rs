//! `CREATE TABLE new (LIKE src INCLUDING ...)` names every index and index-backed constraint it
//! copies after the new table, never after the source: `<new>_pkey`, `<new>_<columns>_key`,
//! `<new>_<columns>_idx` and `<new>_<columns>_excl`, with a number after the label when the name is
//! taken. A copied `CHECK` with a name the engine chose for the source (`<src>_check`,
//! `<src>_check<N>`) is named after the new table; one the user named keeps its name, whatever it
//! starts with, and no other name the copy chooses takes it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused};

/// The source table `zz_a` with a key of each kind and indexes named after it and not.
async fn source(root: &mut Conn) {
    ok(
        root,
        "CREATE TABLE zz_a (id INT PRIMARY KEY, e TEXT UNIQUE, n INT CHECK (n > 0), m INT, \
         CONSTRAINT my_chk CHECK (m < 100), UNIQUE (e, m))",
    )
    .await;
    ok(root, "CREATE INDEX zz_a_m_idx ON zz_a (m)").await;
    ok(root, "CREATE INDEX custom_ix ON zz_a (n, m)").await;
    ok(root, "CREATE INDEX low_e ON zz_a (lower(e))").await;
}

/// The constraints of `table`, as `name:type` in name order.
async fn constraints(root: &mut Conn, table: &str) -> String {
    one(
        root,
        &format!(
            "SELECT string_agg(constraint_name || ':' || constraint_type, ',' ORDER BY \
             constraint_name) FROM information_schema.table_constraints WHERE table_name = \
             '{table}' AND constraint_name NOT LIKE 'nusadb_%'"
        ),
    )
    .await
}

/// The plain-column indexes of `table`, in name order.
async fn indexes(root: &mut Conn, table: &str) -> String {
    one(
        root,
        &format!(
            "SELECT string_agg(DISTINCT index_name, ',' ORDER BY index_name) FROM \
             information_schema.statistics WHERE table_name = '{table}'"
        ),
    )
    .await
}

/// Whether an index named `name` exists, by dropping it.
async fn drops_index(root: &mut Conn, name: &str) -> bool {
    wire_session::run(root, &format!("DROP INDEX \"{name}\""))
        .await
        .is_ok()
}

#[tokio::test]
async fn a_copy_names_its_keys_and_indexes_after_itself() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    source(root).await;
    ok(root, "CREATE TABLE zz_b (LIKE zz_a INCLUDING ALL)").await;
    let checks = one(
        root,
        "SELECT count(*) FROM information_schema.table_constraints WHERE table_name = 'zz_b' \
         AND constraint_type = 'CHECK' AND constraint_name = 'my_chk'",
    )
    .await;
    assert_eq!(checks, "1");
    let keys = constraints(root, "zz_b").await;
    for name in [
        "my_chk:CHECK",
        "zz_b_check1:CHECK",
        "zz_b_e_key:UNIQUE",
        "zz_b_e_m_key:UNIQUE",
        "zz_b_pkey:PRIMARY KEY",
    ] {
        assert!(keys.contains(name), "{name} missing from {keys}");
    }
    assert!(!keys.contains("zz_a_"), "a name of the source in {keys}");
    assert_eq!(
        indexes(root, "zz_b").await,
        "zz_b_e_key,zz_b_e_m_key,zz_b_m_idx,zz_b_n_m_idx,zz_b_pkey"
    );
    assert!(drops_index(root, "zz_b_lower_idx").await);
    // The copy enforces what it copied.
    ok(root, "INSERT INTO zz_b VALUES (1, 'x', 1, 1)").await;
    refused(root, "INSERT INTO zz_b VALUES (1, 'y', 1, 1)", "23505").await;
    refused(root, "INSERT INTO zz_b VALUES (2, 'x', 1, 1)", "23505").await;
    refused(root, "INSERT INTO zz_b VALUES (3, 'z', 0, 1)", "23514").await;
}

/// A copy of a copy made after the first copy was renamed is named after itself too, so it does
/// not collide with the names the renamed table kept.
#[tokio::test]
async fn a_copy_of_a_renamed_copy_does_not_collide() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    source(root).await;
    ok(root, "CREATE TABLE zz_b (LIKE zz_a INCLUDING ALL)").await;
    ok(root, "ALTER TABLE zz_b RENAME TO zz_c").await;
    ok(root, "CREATE TABLE zz_d (LIKE zz_c INCLUDING ALL)").await;
    assert_eq!(
        indexes(root, "zz_d").await,
        "zz_d_e_key,zz_d_e_m_key,zz_d_m_idx,zz_d_n_m_idx,zz_d_pkey"
    );
    assert!(drops_index(root, "zz_d_lower_idx").await);
    ok(root, "CREATE TABLE zz_e (LIKE zz_d INCLUDING INDEXES)").await;
    assert_eq!(
        indexes(root, "zz_e").await,
        "zz_e_e_key,zz_e_e_m_key,zz_e_m_idx,zz_e_n_m_idx,zz_e_pkey"
    );
}

#[tokio::test]
async fn a_name_that_is_taken_gets_a_number() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    source(root).await;
    // An index of another table already holds the names a copy `zz_h` would take first.
    ok(root, "CREATE TABLE other (a INT, b INT)").await;
    ok(root, "CREATE INDEX zz_h_m_idx ON other (a)").await;
    ok(root, "CREATE INDEX zz_h_pkey ON other (b)").await;
    ok(root, "CREATE INDEX zz_h_pkey1 ON other (a, b)").await;
    ok(root, "CREATE TABLE zz_h (LIKE zz_a INCLUDING INDEXES)").await;
    assert_eq!(
        indexes(root, "zz_h").await,
        "zz_h_e_key,zz_h_e_m_key,zz_h_m_idx1,zz_h_n_m_idx,zz_h_pkey2"
    );
    // Two keys over the same columns in one copy are told apart too.
    ok(root, "CREATE TABLE twice (a INT)").await;
    ok(root, "CREATE INDEX twice_1 ON twice (a)").await;
    ok(root, "CREATE INDEX twice_2 ON twice (a)").await;
    ok(
        root,
        "CREATE TABLE twice_copy (LIKE twice INCLUDING INDEXES)",
    )
    .await;
    assert_eq!(
        indexes(root, "twice_copy").await,
        "twice_copy_a_idx,twice_copy_a_idx1"
    );
}

#[tokio::test]
async fn long_names_and_other_schemas_are_named_whole() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let long = "abcdefghij_abcdefghij_abcdefghij_abcdefghij_abcdefghij_abcdef";
    let column = "a_very_long_column_name_that_goes_on_and_on";
    ok(
        root,
        &format!("CREATE TABLE {long} (id INT PRIMARY KEY, {column} INT UNIQUE)"),
    )
    .await;
    ok(
        root,
        &format!("CREATE TABLE {long}g (LIKE {long} INCLUDING ALL)"),
    )
    .await;
    assert_eq!(
        indexes(root, &format!("{long}g")).await,
        format!("{long}g_{column}_key,{long}g_pkey")
    );
    // Outside the default schema the copied names carry the schema; a key CREATE TABLE declares
    // itself is named after the bare table name, in the table's schema.
    source(root).await;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE app.zz_s (LIKE zz_a INCLUDING ALL)").await;
    ok(root, "CREATE TABLE app.plain (id INT PRIMARY KEY)").await;
    assert_eq!(
        indexes(root, "plain").await,
        "plain_pkey",
        "the names a CREATE TABLE in a schema gives"
    );
    assert_eq!(
        indexes(root, "zz_s").await,
        "app.zz_s_e_key,app.zz_s_e_m_key,app.zz_s_m_idx,app.zz_s_n_m_idx,app.zz_s_pkey"
    );
}

#[tokio::test]
async fn an_exclusion_constraint_is_named_after_the_copy() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(
        root,
        "CREATE TABLE booking (room INT, span INT4RANGE, EXCLUDE USING gist (room WITH =, span \
         WITH &&))",
    )
    .await;
    ok(root, "CREATE TABLE booking2 (LIKE booking INCLUDING ALL)").await;
    let keys = constraints(root, "booking2").await;
    assert_eq!(keys, "booking2_room_span_excl:EXCLUDE");
    ok(root, "INSERT INTO booking2 VALUES (1, '[1,5)')").await;
    refused(root, "INSERT INTO booking2 VALUES (1, '[3,8)')", "23P01").await;
}

#[tokio::test]
async fn a_like_clause_beside_another_element_is_refused_as_unsupported() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    source(root).await;
    ok(root, "CREATE TABLE zz_x (b INT UNIQUE)").await;
    for sql in [
        "CREATE TABLE zz_f (LIKE zz_a INCLUDING ALL, LIKE zz_x INCLUDING ALL)",
        "CREATE TABLE zz_f (LIKE zz_a, extra INT)",
        "CREATE TABLE zz_f (extra INT, LIKE zz_a)",
        "CREATE TABLE IF NOT EXISTS public.zz_f (LIKE zz_a, PRIMARY KEY (id))",
    ] {
        refused(root, sql, "0A000").await;
    }
}

/// A `CHECK` the user named keeps its name in the copy even when the name starts with the source's,
/// so it is dropped by that name; one the engine named for the source is named after the copy,
/// numbered as the engine numbers them.
#[tokio::test]
async fn a_check_the_user_named_keeps_its_name() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(
        root,
        "CREATE TABLE za (id INT PRIMARY KEY, n INT CHECK (n > 0), m INT CHECK (m > -10), \
         CONSTRAINT za_user CHECK (n < 1000), CONSTRAINT za_checked CHECK (m < 100), CONSTRAINT \
         za_check_m CHECK (m <> 7))",
    )
    .await;
    ok(root, "ALTER TABLE za ADD CHECK (n <> 5)").await;
    ok(root, "CREATE TABLE zb (LIKE za INCLUDING ALL)").await;
    let checks = one(
        root,
        "SELECT string_agg(constraint_name, ',' ORDER BY constraint_name) FROM \
         information_schema.table_constraints WHERE table_name = 'zb' AND constraint_type = \
         'CHECK' AND constraint_name NOT LIKE 'nusadb_%'",
    )
    .await;
    assert_eq!(
        checks,
        "za_check_m,za_checked,za_user,zb_check,zb_check1,zb_check2"
    );
    // Each kept name names the copy's constraint, which the copy enforces until it is dropped.
    refused(root, "INSERT INTO zb VALUES (1, 1000, 1)", "23514").await;
    ok(root, "ALTER TABLE zb DROP CONSTRAINT za_user").await;
    ok(root, "INSERT INTO zb VALUES (1, 1000, 1)").await;
    ok(root, "ALTER TABLE zb DROP CONSTRAINT za_checked").await;
    ok(root, "ALTER TABLE zb DROP CONSTRAINT za_check_m").await;
    ok(root, "ALTER TABLE zb DROP CONSTRAINT zb_check1").await;
    // The source keeps every one of its own.
    refused(root, "ALTER TABLE za DROP CONSTRAINT zb_check1", "42704").await;
    ok(root, "ALTER TABLE za DROP CONSTRAINT za_user").await;
}

/// A name the copy keeps is never given to another of its constraints, whatever order the source
/// lists them in: a check the engine named for the source whose new name a user's check already
/// holds, declared before it or after it, takes a number, and so does a key whose name a user's
/// check holds. Each name then stands for one constraint, which it drops.
#[tokio::test]
async fn a_name_the_copy_keeps_is_not_given_to_another_constraint() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE xa (id INT, n INT CHECK (n > 0), CONSTRAINT xb_check1 CHECK (n < 100))",
        "CREATE TABLE xa2 (id INT, CONSTRAINT xb2_check1 CHECK (id < 100), n INT CHECK (n > 0))",
        "CREATE TABLE xa4 (id INT, n INT CHECK (n > 0), m INT CHECK (m > 0), CONSTRAINT xb4_check1 \
         CHECK (n < 100), CONSTRAINT xb4_check11 CHECK (m < 100), CONSTRAINT xb4_check2 CHECK (n \
         <> 7))",
        "CREATE TABLE ya (id INT PRIMARY KEY, e TEXT UNIQUE, CONSTRAINT yb_pkey CHECK (id > 0), \
         CONSTRAINT yb_e_key CHECK (e <> 'x'))",
    ] {
        ok(root, sql).await;
    }
    for (source, copy, want) in [
        ("xa", "xb", "xb_check1:CHECK,xb_check11:CHECK"),
        ("xa2", "xb2", "xb2_check1:CHECK,xb2_check11:CHECK"),
        (
            "xa4",
            "xb4",
            "xb4_check1:CHECK,xb4_check11:CHECK,xb4_check12:CHECK,xb4_check2:CHECK,xb4_check21:CHECK",
        ),
        (
            "ya",
            "yb",
            "yb_e_key:CHECK,yb_e_key1:UNIQUE,yb_pkey:CHECK,yb_pkey1:PRIMARY KEY",
        ),
    ] {
        ok(
            root,
            &format!("CREATE TABLE {copy} (LIKE {source} INCLUDING ALL)"),
        )
        .await;
        assert_eq!(constraints(root, copy).await, want, "LIKE {source}");
    }
    // The user's check keeps its name and the engine's its number; each is enforced by itself.
    refused(root, "INSERT INTO xb VALUES (1, 0)", "23514").await;
    refused(root, "INSERT INTO xb VALUES (1, 100)", "23514").await;
    ok(root, "ALTER TABLE xb DROP CONSTRAINT xb_check1").await;
    ok(root, "INSERT INTO xb VALUES (1, 100)").await;
    refused(root, "INSERT INTO xb VALUES (2, 0)", "23514").await;
    ok(root, "ALTER TABLE xb DROP CONSTRAINT xb_check11").await;
    ok(root, "INSERT INTO xb VALUES (2, 0)").await;
    // The check named as a key would be drops alone; the key stays under its own name.
    ok(root, "ALTER TABLE yb DROP CONSTRAINT yb_pkey").await;
    ok(root, "INSERT INTO yb VALUES (0, 'a')").await;
    refused(root, "INSERT INTO yb VALUES (0, 'b')", "23505").await;
    ok(root, "ALTER TABLE yb DROP CONSTRAINT yb_pkey1").await;
    ok(root, "INSERT INTO yb VALUES (0, 'b')").await;
    // The source keeps every name of its own.
    ok(root, "ALTER TABLE xa DROP CONSTRAINT xa_check1").await;
    ok(root, "ALTER TABLE xa DROP CONSTRAINT xb_check1").await;
}

/// A check the copy leaves out holds no name in it: copied without `INCLUDING CONSTRAINTS`, the
/// keys take the names a user's check of the source holds.
#[tokio::test]
async fn a_check_the_copy_leaves_out_holds_no_name_in_it() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(
        root,
        "CREATE TABLE ya (id INT PRIMARY KEY, e TEXT UNIQUE, CONSTRAINT yd_pkey CHECK (id > 0), \
         CONSTRAINT yd_e_key CHECK (e <> 'x'))",
    )
    .await;
    ok(root, "CREATE TABLE yd (LIKE ya INCLUDING INDEXES)").await;
    assert_eq!(
        constraints(root, "yd").await,
        "yd_e_key:UNIQUE,yd_pkey:PRIMARY KEY"
    );
    ok(root, "INSERT INTO yd VALUES (0, 'x')").await;
}
