//! A view, materialized view, row-level security policy, trigger `WHEN` condition or column
//! default notes each sequence it calls `nextval`, `currval` or `setval` on by a name known when it
//! is made, whatever the spelling (`'app.ids'`, `('app.ids')::regclass`, `"nextval"('ids')`,
//! `nextval(('ids'))`), with the identity the engine gave that sequence. `DROP SEQUENCE` and
//! `DROP SCHEMA ... CASCADE` are held up by that note, and the definition reads that sequence and no
//! other: a sequence made later under the name, by anyone, is refused with `42P01`, never read.
//!
//! The fixture `earlier_release_sequence_readers.wal` is the log of a data directory the release
//! before this one wrote, with the roles `alice` (`CREATEDB`), `bob`, `carol` (`CREATEDB`) and
//! `mallory` (`CREATEDB`), and, all readable and usable by every role:
//!
//! - `alice`'s sequences `public.q_v1` to `public.q_v4`, each from 100, read by her views `app.v1`
//!   (`nextval('public.q_v1')`), `app.v2` (`nextval(('public.q_v2')::regclass)`), `app.v3`
//!   (`nextval('q_v3')`) and `app.v4` (`nextval(('public.q_v4'))`);
//! - `alice`'s `public.q_m` (from 100) read by her materialized view `public.m`
//!   (`SELECT nextval(('public.q_m')) AS n`), and `public.q_p` (from 100) read by the policy `pp`
//!   of her table `app.pt (id)`, `USING (currval(('public.q_p')::regclass) > 0 OR true)`,
//!   row-level security on, holding `1`;
//! - `alice`'s `public.q_w2` and `public.q_w6` (from 100) read by the conditions `WHEN
//!   (nextval(('q_w2')::regclass) > 0)` and `WHEN ("nextval"('q_w6') > 0)` of the triggers `w2`
//!   on `app.t_w2 (id)` and `w6` on `app.t_w6 (id)`, both running `app.note()`, which writes
//!   `TG_NAME:NEW.id` into `app.log (m)`;
//! - `alice`'s `public.q_c1` (from 100) drawn by the default `nextval('q_c1')` of `app.t_c1 (a,
//!   x)`;
//! - `carol`'s schema `cs` with the sequence `ids` (from 100), read by `alice`'s view `app.vc`
//!   (`nextval(('cs.ids')::regclass)`);
//! - the sequence `app.mseq` (from 7000), which `mallory` made in `alice`'s schema while she could,
//!   read by `alice`'s view `app.vm`, made under the path `app, public` as `nextval('mseq')`.
//!
//! The fixture `downgraded_sequence_readers.wal` is the log of a data directory this release wrote
//! and the release before it then opened. This release made, with the roles `alice` (`CREATEDB`),
//! `bob` and `mallory` (`CREATEDB`), `alice`'s sequences `public.s2`, `public.s3`, `public.s4`,
//! `public.sm`, `public.sp` and `public.sw` (from 100), all usable by every role, and over them:
//! her views `app.v2` (`nextval(('public.s2')::regclass)`), `app.v3` (`nextval('s3')`) and
//! `app.v4` (`nextval(('public.s4'))`), readable by every role; her materialized view `public.m`
//! (`SELECT nextval(('public.sm')) AS n`); the policy `pp` of her table `app.pt (id)`, `USING
//! (currval(('public.sp')::regclass) > 0 OR true)`, row-level security on, holding `1` and
//! readable by every role; and the trigger `w` on `app.tw (id)`, writable by every role, `WHEN
//! (nextval(('sw')::regclass) > 0)`, running `app.note()`, which writes `TG_NAME:NEW.id` into
//! `app.log (m)`. The earlier release then let `alice` drop the six sequences, which it held for
//! none of them, and `mallory` made them again (from 9000), usable by every role; it refreshed
//! `public.m` and wrote `3` into `app.tw` over them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, ok, one, open, open_as_the_server_does, refused};

/// The engine over `path`, opened as the server opens it.
fn reopened(path: &Path) -> Arc<dyn StorageEngine> {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(path).expect("open"));
    open_as_the_server_does(&*engine);
    engine
}

/// The engine over a copy of the fixture `name` in `dir`, opened as the server opens it, with the
/// lines it logged.
fn earlier(dir: &Path, name: &str) -> (Arc<dyn StorageEngine>, Vec<String>) {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
        &wal,
    )
    .expect("copy the fixture");
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).expect("open"));
    let lines = open_as_the_server_does(&*engine);
    (engine, lines)
}

/// Wait for the sessions over `engine` to let go of it, so that it can be opened again.
async fn let_go(engine: Arc<dyn StorageEngine>) {
    for _ in 0..500 {
        if Arc::strong_count(&engine) == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("a session did not end");
}

/// Run each statement of `script` as `conn`, refusing none.
async fn all_ok(conn: &mut Conn, script: &[&str]) {
    for sql in script {
        ok(conn, sql).await;
    }
}

/// The roles `alice`, `bob`, `carol` and `mallory` over `engine`, `alice` with the schema `app`
/// holding the trigger function `note()` and the table `log`.
async fn roles(engine: &Arc<dyn StorageEngine>) -> (Conn, Conn, Conn, Conn) {
    let mut root = open(engine, wire_session::ROOT).await;
    all_ok(
        &mut root,
        &[
            "CREATE ROLE alice LOGIN CREATEDB",
            "CREATE ROLE bob LOGIN",
            "CREATE ROLE carol LOGIN CREATEDB",
            "CREATE ROLE mallory LOGIN CREATEDB",
            "GRANT CREATE ON SCHEMA public TO alice, carol, mallory",
        ],
    )
    .await;
    let mut alice = open(engine, "alice").await;
    all_ok(
        &mut alice,
        &[
            "CREATE SCHEMA app",
            "GRANT USAGE ON SCHEMA app TO PUBLIC",
            "CREATE TABLE app.log (m TEXT)",
            "GRANT INSERT, SELECT ON app.log TO PUBLIC",
            "CREATE FUNCTION app.note() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN INSERT \
             INTO app.log VALUES (TG_NAME || ':' || NEW.id::text); RETURN NEW; END $$",
        ],
    )
    .await;
    (
        alice,
        open(engine, "bob").await,
        open(engine, "carol").await,
        open(engine, "mallory").await,
    )
}

/// `alice`'s sequence `public.<name>` from 100, usable by every role.
async fn sequence(alice: &mut Conn, name: &str) {
    ok(alice, &format!("CREATE SEQUENCE public.{name} START 100")).await;
    ok(
        alice,
        &format!("GRANT USAGE, SELECT, UPDATE ON SEQUENCE public.{name} TO PUBLIC"),
    )
    .await;
}

/// Each spelling of a view's sequence call, with the name of the sequence it reads.
const VIEW_SPELLINGS: [(&str, &str); 8] = [
    ("q_v1", "nextval('public.q_v1')"),
    ("q_v2", "nextval(('public.q_v2')::regclass)"),
    ("q_v3", "nextval('q_v3')"),
    ("q_v4", "nextval(('public.q_v4'))"),
    ("q_v5", "\"nextval\"('q_v5')"),
    ("q_v6", "nextval(E'public.q_v6')"),
    ("q_v7", "nextval(CAST(('q_v7') AS regclass))"),
    ("q_v8", "nextval(('public.q_v8')::text::regclass)"),
];

/// Each spelling of a trigger condition's sequence call, with the name of the sequence it reads.
const WHEN_SPELLINGS: [(&str, &str); 13] = [
    ("q_w1", "nextval('q_w1'::regclass) > 0"),
    ("q_w2", "nextval(('q_w2')::regclass) > 0"),
    ("q_w3", "nextval(('q_w3')) > 0"),
    ("q_w4", "nextval('public.q_w4') > 0"),
    ("q_w5", "nextval(CAST('q_w5' AS regclass)) > 0"),
    ("q_w6", "\"nextval\"('q_w6') > 0"),
    ("q_w7", "NEXTVAL('q_w7') > 0"),
    ("q_w8", "nextval('q_w8'::text) > 0"),
    ("q_w9", "nextval(('public.q_w9')::regclass) > 0"),
    ("q_w10", "nextval(/*c*/'q_w10') > 0"),
    ("q_w11", "nextval( 'q_w11') > 0"),
    ("q_w12", "nextval('\"q_w12\"') > 0"),
    ("q_w13", "nextval('\"public\".\"q_w13\"') > 0"),
];

/// A view, a materialized view, a policy, a trigger condition and a column default each hold up
/// the drop of the sequence they call, whatever the spelling of the call: a name with its schema,
/// one alone found through the path, one in parentheses, cast, quoted as a function name or as an
/// escape string. Each still reads it once the database opens again, and no drop is let through
/// then either.
#[tokio::test]
async fn every_spelling_of_a_sequence_call_holds_its_drop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let engine = reopened(&path);
    let (mut alice, mut bob, _, _) = roles(&engine).await;
    for (seq, call) in VIEW_SPELLINGS {
        sequence(&mut alice, seq).await;
        let view = seq.replace("q_", "");
        ok(
            &mut alice,
            &format!("CREATE VIEW app.{view} AS SELECT {call} AS n"),
        )
        .await;
        ok(&mut alice, &format!("GRANT SELECT ON app.{view} TO PUBLIC")).await;
    }
    for (seq, condition) in WHEN_SPELLINGS {
        sequence(&mut alice, seq).await;
        let table = seq.replace("q_", "t_");
        all_ok(
            &mut alice,
            &[
                &format!("CREATE TABLE app.{table} (id INT)"),
                &format!("GRANT INSERT ON app.{table} TO PUBLIC"),
                &format!(
                    "CREATE TRIGGER {} BEFORE INSERT ON app.{table} FOR EACH ROW WHEN \
                     ({condition}) EXECUTE FUNCTION app.note()",
                    seq.replace("q_", "")
                ),
            ],
        )
        .await;
    }
    for seq in ["q_m", "q_p", "q_c1", "q_c2"] {
        sequence(&mut alice, seq).await;
    }
    all_ok(
        &mut alice,
        &[
            "CREATE MATERIALIZED VIEW app.m AS SELECT nextval(('public.q_m')) AS n",
            "CREATE TABLE app.pt (id INT)",
            "INSERT INTO app.pt VALUES (1)",
            "GRANT SELECT ON app.pt TO PUBLIC",
            "ALTER TABLE app.pt ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY pp ON app.pt USING (currval(('public.q_p')::regclass) > 0 OR true)",
            "CREATE TABLE app.t_c1 (a BIGINT DEFAULT nextval('q_c1'), x INT)",
            "CREATE TABLE app.t_c2 (a BIGINT DEFAULT nextval(CAST('q_c2' AS regclass)), x INT)",
            "GRANT INSERT, SELECT ON app.t_c1, app.t_c2 TO PUBLIC",
        ],
    )
    .await;
    let readers: Vec<&str> = VIEW_SPELLINGS
        .iter()
        .chain(&WHEN_SPELLINGS)
        .map(|(seq, _)| *seq)
        .chain(["q_m", "q_p", "q_c1", "q_c2"])
        .collect();
    for seq in &readers {
        refused(&mut alice, &format!("DROP SEQUENCE public.{seq}"), "2BP01").await;
    }
    for (seq, _) in VIEW_SPELLINGS {
        let view = seq.replace("q_", "");
        assert_eq!(
            one(&mut bob, &format!("SELECT n FROM app.{view}")).await,
            "100"
        );
    }
    for (seq, _) in WHEN_SPELLINGS {
        ok(
            &mut bob,
            &format!("INSERT INTO app.{} VALUES (1)", seq.replace("q_", "t_")),
        )
        .await;
    }
    assert_eq!(
        one(&mut alice, "SELECT count(*) FROM app.log").await,
        WHEN_SPELLINGS.len().to_string()
    );
    assert_eq!(one(&mut bob, "SELECT count(*) FROM app.pt").await, "1");
    assert_eq!(
        one(&mut bob, "INSERT INTO app.t_c1 (x) VALUES (1) RETURNING a").await,
        "100"
    );
    drop((alice, bob));
    let_go(engine).await;
    let engine = reopened(&path);
    let mut alice = open(&engine, "alice").await;
    for seq in &readers {
        refused(&mut alice, &format!("DROP SEQUENCE public.{seq}"), "2BP01").await;
    }
    // A sequence goes on past the values it had set aside before the restart.
    let next: i64 = one(&mut alice, "SELECT n FROM app.v2")
        .await
        .parse()
        .unwrap();
    assert!((101..1000).contains(&next), "{next}");
}

/// A condition that compares a column with a text that happens to be a sequence's name calls no
/// sequence function, and holds up the drop of no sequence.
#[tokio::test]
async fn a_condition_comparing_a_text_holds_no_sequence() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, ..) = roles(&engine).await;
    sequence(&mut alice, "ids").await;
    all_ok(
        &mut alice,
        &[
            "CREATE TABLE app.ts (id INT, s TEXT)",
            "CREATE TRIGGER ws BEFORE INSERT ON app.ts FOR EACH ROW WHEN (NEW.s = 'ids') \
             EXECUTE FUNCTION app.note()",
            "CREATE VIEW app.vs AS SELECT 'ids' AS s",
            "DROP SEQUENCE public.ids",
        ],
    )
    .await;
}

/// `DROP SCHEMA ... CASCADE` of a schema holding a sequence is held up by a view outside it that
/// reads the sequence, whatever the spelling of its call, so another role can never make the
/// schema again with a sequence of the name for the view to read.
#[tokio::test]
async fn a_schema_drop_is_held_by_a_view_reading_its_sequence_whatever_the_spelling() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, mut bob, mut carol, _) = roles(&engine).await;
    let spellings = [
        ("ca", "\"nextval\"('ca.ids')"),
        ("cb", "nextval(E'cb.ids')"),
        ("cc", "nextval($$cc.ids$$)"),
        ("cf", "nextval(('cf.ids'::regclass))"),
        ("cg", "nextval(CAST(('cg.ids') AS regclass))"),
        ("ci", "nextval(('ci.ids')::text::regclass)"),
        ("ck", "nextval(('ck.ids')::regclass)"),
        ("cl", "nextval(('cl.ids'))"),
    ];
    for (schema, call) in spellings {
        all_ok(
            &mut carol,
            &[
                &format!("CREATE SCHEMA {schema}"),
                &format!("GRANT USAGE ON SCHEMA {schema} TO PUBLIC"),
                &format!("CREATE SEQUENCE {schema}.ids START 100"),
                &format!("GRANT USAGE, SELECT, UPDATE ON SEQUENCE {schema}.ids TO PUBLIC"),
            ],
        )
        .await;
        all_ok(
            &mut alice,
            &[
                &format!("CREATE VIEW app.v{schema} AS SELECT {call} AS n"),
                &format!("GRANT SELECT ON app.v{schema} TO PUBLIC"),
            ],
        )
        .await;
        assert_eq!(
            one(&mut bob, &format!("SELECT n FROM app.v{schema}")).await,
            "100"
        );
        refused(
            &mut carol,
            &format!("DROP SCHEMA {schema} CASCADE"),
            "2BP01",
        )
        .await;
        refused(&mut carol, &format!("DROP SEQUENCE {schema}.ids"), "2BP01").await;
    }
}

/// A view made by the release before this one reads the sequence its name found then, whatever
/// the spelling, and holds up its drop once this release opens the database; so do a materialized
/// view, a policy, a trigger condition and a column default, and a schema drop is held up the same
/// way. One that reads another role's sequence keeps reading it, is listed in
/// `information_schema.nusadb_routine_foreign_reads` and is named in a line. Opening again changes
/// nothing.
#[tokio::test]
async fn definitions_an_earlier_release_made_hold_the_sequences_they_read() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier(dir.path(), "earlier_release_sequence_readers.wal");
    let want = "view app.vm reads the sequence app.mseq, which mallory owns, not the owner of the \
                view; it is listed in information_schema.nusadb_routine_foreign_reads";
    assert!(lines.iter().any(|line| line == want), "{lines:?}");
    assert_eq!(
        lines.iter().filter(|line| line.contains(" owns, ")).count(),
        1,
        "{lines:?}"
    );
    let mut alice = open(&engine, "alice").await;
    let mut bob = open(&engine, "bob").await;
    let mut carol = open(&engine, "carol").await;
    for seq in [
        "public.q_v1",
        "public.q_v2",
        "public.q_v3",
        "public.q_v4",
        "public.q_m",
        "public.q_p",
        "public.q_w2",
        "public.q_w6",
        "public.q_c1",
    ] {
        refused(&mut alice, &format!("DROP SEQUENCE {seq}"), "2BP01").await;
    }
    refused(&mut carol, "DROP SCHEMA cs CASCADE", "2BP01").await;
    assert_eq!(
        one(
            &mut alice,
            "SELECT string_agg(routine_type || ' ' || routine_schema || '.' || routine_name || ' ' \
             || reads, '; ') FROM information_schema.nusadb_routine_foreign_reads"
        )
        .await,
        "VIEW app.vm sequence app.mseq"
    );
    assert_eq!(
        one(
            &mut bob,
            "SELECT (SELECT n FROM app.v2) || ',' || (SELECT n FROM app.v3) || ',' || \
             (SELECT n FROM app.vc) || ',' || (SELECT n FROM app.vm)"
        )
        .await,
        // A sequence goes on past the values the earlier release had set aside.
        "132,132,132,7032"
    );
    ok(&mut bob, "INSERT INTO app.t_w2 VALUES (2)").await;
    ok(&mut bob, "INSERT INTO app.t_w6 VALUES (2)").await;
    assert_eq!(
        one(
            &mut alice,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "w2:1,w2:2,w6:1,w6:2"
    );
    drop((alice, bob, carol));
    let_go(engine).await;
    let wal = dir.path().join("btree.wal");
    let again: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).expect("open"));
    assert_eq!(open_as_the_server_does(&*again), Vec::<String>::new());
    let mut alice = open(&again, "alice").await;
    refused(&mut alice, "DROP SEQUENCE public.q_v3", "2BP01").await;
}

/// A view, a materialized view, a policy or a trigger condition this release made over a sequence
/// that the release before it then let be dropped and made again by another role never reads that
/// other sequence once this release opens the database: each is refused with `42P01`, as the
/// sequence it was made over is gone. Opening the database logs nothing for them: each keeps the
/// note this release wrote.
#[tokio::test]
async fn a_definition_whose_sequence_was_made_again_under_an_earlier_release_reads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier(dir.path(), "downgraded_sequence_readers.wal");
    assert_eq!(lines, Vec::<String>::new());
    let mut bob = open(&engine, "bob").await;
    let mut alice = open(&engine, "alice").await;
    for view in ["app.v2", "app.v3", "app.v4"] {
        refused(&mut bob, &format!("SELECT n FROM {view}"), "42P01").await;
        refused(&mut alice, &format!("SELECT n FROM {view}"), "42P01").await;
    }
    refused(&mut alice, "REFRESH MATERIALIZED VIEW public.m", "42P01").await;
    refused(&mut bob, "SELECT count(*) FROM app.pt", "42P01").await;
    refused(&mut bob, "INSERT INTO app.tw VALUES (4)", "42P01").await;
    assert_eq!(
        one(
            &mut alice,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "w:1,w:2,w:3"
    );
    // Made again by its owner, a view reads the sequence of the name as it is now.
    ok(
        &mut alice,
        "CREATE OR REPLACE VIEW app.v3 AS SELECT nextval('s3') AS n",
    )
    .await;
    // The sequence goes on past the values the earlier release had set aside.
    let next: i64 = one(&mut alice, "SELECT n FROM app.v3")
        .await
        .parse()
        .unwrap();
    assert!((9000..10000).contains(&next), "{next}");
}
