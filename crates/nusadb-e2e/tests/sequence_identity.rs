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
//! `bob` and `mallory` (`CREATEDB`), `alice`'s sequences `public.s2` to `public.s7`, `public.sm`,
//! `public.sp` and `public.sw` (from 100), all usable by every role, and over them: her views
//! `app.v2` (`nextval(('public.s2')::regclass)`), `app.v3` (`nextval('s3')`), `app.v4`
//! (`nextval(('public.s4'))`), `app.v5` (`nextval('public.s5')`) and `app.v7`
//! (`nextval('public.s7')`), readable by every role, and `app.v6` (`nextval('public.s6')`); her
//! materialized view `public.m`
//! (`SELECT nextval(('public.sm')) AS n`); the policy `pp` of her table `app.pt (id)`, `USING
//! (currval(('public.sp')::regclass) > 0 OR true)`, row-level security on, holding `1` and
//! readable by every role; and the trigger `w` on `app.tw (id)`, writable by every role, `WHEN
//! (nextval(('sw')::regclass) > 0)`, running `app.note()`, which writes `TG_NAME:NEW.id` into
//! `app.log (m)`. The earlier release then let `alice` drop the six sequences, which it held for
//! none of them, and `mallory` made them again (from 9000), usable by every role. It let `alice`
//! drop `public.s5`, `mallory` make it again (from 9000, usable by every role), and `alice`
//! replace `app.v5` with the same text, then drop `app.v6`. It let `alice` drop `public.s7`,
//! `mallory` make it again (from 9000, usable by every role), and `alice` rename `app.v7` to
//! `app.v8`; it refreshed `public.m` and wrote `3` into `app.tw`.
//!
//! The fixture `changed_trigger_readers.wal` is the log of a data directory this release wrote and
//! the release before it then opened. This release made, with the same roles, `alice`'s sequences
//! `public.s1`, `public.s2`, `public.s3` and `public.s5` to `public.s7` (from 100 times their
//! number), usable by every role; her triggers `w1`, `w2`, `w3` and `w7` on `app.tw1`, `app.tw2`,
//! `app.tw3` and `app.tw7 (id)`, writable by every role, with the conditions `WHEN
//! (nextval('public.s1') > 0)`, `WHEN (nextval('public.s2') > 0)`, `WHEN (nextval('s3') > 0)` and
//! `WHEN (nextval('public.s7') > 0)`, running `app.note()`, which writes `TG_NAME:NEW.id` into
//! `app.log (m)`; her trigger `w4` on `app.tw4 (id)` running `app.mark()`, which writes
//! `TG_NAME:` and `nextval('public.s6')` into `app.log`; and her function `app.f5()`, `SELECT
//! nextval('public.s5')`. The earlier release let `alice` drop each of those sequences and
//! `mallory` make it again (from 9000 plus 100 times its number), usable by every role; and before
//! that, `alice` drop and make `w1` again with the same text, and rename `w2` to `w2b` and `w3` to
//! `w3b`; after it, she replaced `app.mark()` and `app.f5()` with the same text. `w7` it left as
//! it was.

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
/// sequence it was made over is gone, and keeps the note this release wrote. A view that release
/// replaced or renamed is noted again as it reads now, with a warning naming the sequence, and is
/// listed for review as it reads a sequence of another role; the note of a view that release
/// dropped is removed.
#[tokio::test]
async fn a_definition_whose_sequence_was_made_again_under_an_earlier_release_reads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut lines) = earlier(dir.path(), "downgraded_sequence_readers.wal");
    lines.sort();
    let line = |view: &str, sequence: &str| {
        format!(
            "view app.{view} was made or changed by an earlier release since this release noted \
             the sequences it reads; it now reads the sequence public.{sequence}, which mallory \
             owns, not the owner of the view; it is listed in \
             information_schema.nusadb_routine_foreign_reads"
        )
    };
    assert_eq!(lines, vec![line("v5", "s5"), line("v8", "s7")]);
    let mut root = open(&engine, wire_session::ROOT).await;
    assert_eq!(
        one(
            &mut root,
            "SELECT count(*) FROM nusadb_view_search_paths WHERE name LIKE 'app.v6%'"
        )
        .await,
        "0"
    );
    assert_eq!(
        one(
            &mut root,
            "SELECT reads FROM information_schema.nusadb_routine_foreign_reads WHERE routine_name = 'v5'"
        )
        .await,
        "sequence public.s5"
    );
    assert_eq!(
        one(
            &mut root,
            "SELECT reads FROM information_schema.nusadb_routine_foreign_reads WHERE routine_name = 'v8'"
        )
        .await,
        "sequence public.s7"
    );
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

/// A trigger condition, and a routine a trigger runs or anyone calls, that the release before this
/// one made again, renamed or replaced after this release noted the database is noted again as it
/// reads now, with a warning naming each sequence it reads, and is listed for review as it reads a
/// sequence of another role, however it names the sequence. A condition that release left as it was
/// reads nothing of the sequence made again under its name. Opening again logs nothing.
#[tokio::test]
async fn a_trigger_or_routine_an_earlier_release_changed_is_reported_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut lines) = earlier(dir.path(), "changed_trigger_readers.wal");
    lines.sort();
    let line = |label: &str, sequence: &str, owned: &str| {
        format!(
            "{label} was made or changed by an earlier release since this release noted the \
             sequences it reads; it now reads the sequence public.{sequence}, which mallory owns, \
             not the owner of the {owned}; it is listed in \
             information_schema.nusadb_routine_foreign_reads"
        )
    };
    let mut expected = vec![
        line("function app.f5()", "s5", "routine"),
        line("function app.mark()", "s6", "routine"),
        line("trigger w1 on app.tw1", "s1", "table"),
        line("trigger w2b on app.tw2", "s2", "table"),
        line("trigger w3b on app.tw3", "s3", "table"),
    ];
    expected.sort();
    assert_eq!(lines, expected);
    let mut root = open(&engine, wire_session::ROOT).await;
    assert_eq!(
        one(
            &mut root,
            "SELECT string_agg(routine_name || ':' || reads, ',' ORDER BY routine_name) FROM \
             information_schema.nusadb_routine_foreign_reads"
        )
        .await,
        "f5:sequence public.s5,mark:sequence public.s6,w1:sequence public.s1,\
         w2b:sequence public.s2,w3b:sequence public.s3"
    );
    let mut bob = open(&engine, "bob").await;
    refused(&mut bob, "INSERT INTO app.tw7 VALUES (3)", "42P01").await;
    for table in ["tw1", "tw2", "tw3", "tw4"] {
        ok(&mut bob, &format!("INSERT INTO app.{table} VALUES (3)")).await;
    }
    let mut mallory = open(&engine, "mallory").await;
    ok(&mut mallory, "DROP SEQUENCE public.s7").await;
    drop((root, bob, mallory));
    let_go(engine).await;
    let wal = dir.path().join("btree.wal");
    let again: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).expect("open"));
    assert_eq!(open_as_the_server_does(&*again), Vec::<String>::new());
}

/// The drop of a table or a column, or of a column's default, that owns a `SERIAL` or identity
/// sequence takes the sequence with it only while nothing else reads it: a view, a materialized
/// view, a policy or a trigger condition that calls it refuses the drop with `2BP01`, with
/// `CASCADE` too, as `DROP SEQUENCE` is refused.
#[tokio::test]
async fn a_table_drop_is_held_by_a_definition_reading_its_serial_sequence() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, ..) = roles(&engine).await;
    all_ok(
        &mut alice,
        &[
            "CREATE TABLE public.ser (id SERIAL, x INT)",
            "CREATE TABLE public.idt (id BIGINT GENERATED ALWAYS AS IDENTITY, x INT)",
            "CREATE TABLE public.dft (id SERIAL, x INT)",
            "CREATE TABLE public.col (k INT, id SERIAL)",
            "CREATE TABLE public.cas (id SERIAL, x INT)",
            "CREATE VIEW app.v AS SELECT nextval('public.ser_id_seq') AS n",
            "CREATE MATERIALIZED VIEW app.m AS SELECT currval(('public.idt_id_seq')) AS n \
             WHERE false",
            "CREATE TABLE app.pt (id INT)",
            "ALTER TABLE app.pt ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY pp ON app.pt USING (currval('public.dft_id_seq') > 0 OR true)",
            "CREATE TABLE app.tw (id INT)",
            "CREATE TRIGGER w BEFORE INSERT ON app.tw FOR EACH ROW WHEN \
             (nextval(('col_id_seq')::regclass) > 0) EXECUTE FUNCTION app.note()",
            "CREATE VIEW app.vc AS SELECT nextval('cas_id_seq') AS n",
            "GRANT SELECT ON app.v TO PUBLIC",
        ],
    )
    .await;
    for (sql, names) in [
        ("DROP TABLE public.ser", "view app.v"),
        ("DROP TABLE public.idt", "materialized view app.m"),
        ("ALTER TABLE public.dft DROP COLUMN id", "policy pp"),
        (
            "ALTER TABLE public.dft ALTER COLUMN id DROP DEFAULT",
            "policy pp",
        ),
        ("ALTER TABLE public.col DROP COLUMN id", "trigger w"),
        ("DROP TABLE public.cas CASCADE", "view app.vc"),
    ] {
        let message = wire_session::refusal(&mut alice, sql, "2BP01").await;
        assert!(message.contains(names), "{sql}: {message}");
    }
    assert_eq!(one(&mut alice, "SELECT n FROM app.v").await, "1");
    // Without what read it, the sequence goes with its table.
    all_ok(&mut alice, &["DROP VIEW app.v", "DROP TABLE public.ser"]).await;
    refused(&mut alice, "SELECT nextval('public.ser_id_seq')", "42704").await;
}

/// The sequence the engine gives the id of a dropped one, once it has written a checkpoint and
/// opened again, is another sequence: a definition whose note outlived the sequence it was made
/// over refuses it with `42P01` and never reads it, and the note does not hold up its drop.
#[tokio::test]
async fn a_sequence_given_the_id_of_a_dropped_one_after_a_restart_is_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let engine = reopened(&path);
    let (mut alice, mut bob, _, mallory) = roles(&engine).await;
    sequence(&mut alice, "q").await;
    all_ok(
        &mut alice,
        &[
            "CREATE VIEW app.v AS SELECT nextval('public.q') AS n",
            "GRANT SELECT ON app.v TO PUBLIC",
        ],
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT n FROM app.v").await, "100");
    // The sequence goes as only a drop that holds for nothing would take it, its note left behind.
    let id = engine.lookup_sequence("q").unwrap().unwrap();
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.drop_sequence(txn, id).unwrap();
    engine.commit(txn).unwrap();
    let mut root = open(&engine, wire_session::ROOT).await;
    ok(&mut root, "CHECKPOINT").await;
    drop((alice, bob, mallory, root));
    let_go(engine).await;
    let engine = reopened(&path);
    let mut mallory = open(&engine, "mallory").await;
    all_ok(
        &mut mallory,
        &[
            "CREATE SEQUENCE public.q START 9000",
            "GRANT USAGE, SELECT, UPDATE ON SEQUENCE public.q TO PUBLIC",
        ],
    )
    .await;
    assert_eq!(engine.lookup_sequence("q").unwrap(), Some(id));
    let mut bob = open(&engine, "bob").await;
    refused(&mut bob, "SELECT n FROM app.v", "42P01").await;
    // The view notes the sequence it was made over, not this one, which goes when its owner says.
    ok(&mut mallory, "DROP SEQUENCE public.q").await;
}

/// A materialized view reads the sequence a name alone found when it was made, however the role
/// refreshing it sets its search path; a sequence it names by a value it computes is looked up in
/// the path the view was made under, and read only when the view's owner, a superuser or the role
/// refreshing it owns it.
#[tokio::test]
async fn a_materialized_view_reads_the_sequence_its_name_found_when_it_was_made() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, _, _, mut mallory) = roles(&engine).await;
    all_ok(
        &mut alice,
        &[
            "CREATE SEQUENCE app.ids START 100",
            "CREATE SEQUENCE app.lows START 500",
            "SET search_path = app, public",
            "CREATE MATERIALIZED VIEW public.m AS SELECT nextval('ids') AS n",
            "CREATE TABLE app.names (s TEXT)",
            "INSERT INTO app.names VALUES ('lows')",
            "CREATE MATERIALIZED VIEW public.mc AS SELECT nextval((SELECT s FROM app.names)) AS n",
            "SET search_path = DEFAULT",
        ],
    )
    .await;
    all_ok(
        &mut mallory,
        &[
            "CREATE SEQUENCE public.ids START 9000",
            "CREATE SEQUENCE public.lows START 9000",
            "GRANT USAGE, SELECT, UPDATE ON SEQUENCE public.ids, public.lows TO PUBLIC",
        ],
    )
    .await;
    for (view, next) in [("public.m", "101"), ("public.mc", "501")] {
        ok(&mut alice, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            one(&mut alice, &format!("SELECT n FROM {view}")).await,
            next
        );
    }
    // Dropped, the sequence a computed name found is looked for again in the view's path, where
    // only another role's is left: it is refused, not read.
    all_ok(&mut alice, &["DROP SEQUENCE app.lows"]).await;
    let message =
        wire_session::refusal(&mut alice, "REFRESH MATERIALIZED VIEW public.mc", "42501").await;
    assert!(
        message.contains("materialized view mc reads sequence public.lows"),
        "{message}"
    );
}

/// A definition being made over a sequence and a drop of that sequence never both commit: a drop
/// while the definition is being made is refused with `40001`, and no definition is left noting a
/// dropped sequence.
#[tokio::test]
async fn a_definition_and_a_drop_of_its_sequence_never_both_commit() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, ..) = roles(&engine).await;
    let mut other = open(&engine, "alice").await;
    for seq in ["r1", "r2", "r3"] {
        sequence(&mut alice, seq).await;
    }
    all_ok(
        &mut alice,
        &[
            "CREATE TABLE app.tw (id INT)",
            "CREATE TABLE app.td (k INT)",
        ],
    )
    .await;
    for (seq, make) in [
        (
            "r1",
            "CREATE VIEW app.v1 AS SELECT nextval('public.r1') AS n",
        ),
        (
            "r2",
            "CREATE TRIGGER w BEFORE INSERT ON app.tw FOR EACH ROW WHEN \
             (nextval('public.r2') > 0) EXECUTE FUNCTION app.note()",
        ),
        (
            "r3",
            "ALTER TABLE app.td ADD COLUMN a BIGINT DEFAULT nextval('public.r3')",
        ),
    ] {
        ok(&mut alice, "BEGIN").await;
        ok(&mut alice, make).await;
        refused(&mut other, &format!("DROP SEQUENCE public.{seq}"), "40001").await;
        ok(&mut alice, "COMMIT").await;
        refused(&mut other, &format!("DROP SEQUENCE public.{seq}"), "2BP01").await;
    }
}

/// A definition made while a drop of the sequence its name finds is pending is refused with
/// `40001`, so that once the drop rolls back, no definition reads the sequence without noting it;
/// made again, it holds the sequence.
#[tokio::test]
async fn a_definition_made_while_its_sequence_is_being_dropped_is_refused() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, ..) = roles(&engine).await;
    let mut other = open(&engine, "alice").await;
    sequence(&mut alice, "r4").await;
    all_ok(
        &mut alice,
        &[
            "CREATE TABLE app.td (k INT)",
            "CREATE TABLE app.ser (id SERIAL, x INT)",
        ],
    )
    .await;
    for (drop, make) in [
        (
            "DROP SEQUENCE public.r4",
            "CREATE VIEW app.v4 AS SELECT nextval('public.r4') AS n",
        ),
        (
            "DROP TABLE app.ser",
            "CREATE POLICY ps ON app.td USING (nextval('app.ser_id_seq') > 0)",
        ),
    ] {
        ok(&mut other, "BEGIN").await;
        ok(&mut other, drop).await;
        refused(&mut alice, make, "40001").await;
        ok(&mut other, "ROLLBACK").await;
        ok(&mut alice, make).await;
        refused(&mut other, drop, "2BP01").await;
    }
}

/// A definition over a sequence whose making has not committed is refused with `40001`, rather
/// than noting it without the transaction that makes it; made again once it has, the definition
/// reads and holds it. Made in the transaction that makes the sequence, it does at once.
#[tokio::test]
async fn a_definition_over_a_sequence_still_being_made_is_refused() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut alice, ..) = roles(&engine).await;
    let mut other = open(&engine, "alice").await;
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "CREATE SEQUENCE public.r5 START 50").await;
    refused(
        &mut alice,
        "CREATE VIEW app.v5 AS SELECT nextval('public.r5') AS n",
        "40001",
    )
    .await;
    ok(&mut other, "COMMIT").await;
    ok(
        &mut alice,
        "CREATE VIEW app.v5 AS SELECT nextval('public.r5') AS n",
    )
    .await;
    assert_eq!(one(&mut alice, "SELECT n FROM app.v5").await, "50");
    refused(&mut other, "DROP SEQUENCE public.r5", "2BP01").await;
    ok(&mut alice, "BEGIN").await;
    ok(&mut alice, "CREATE SEQUENCE public.r6 START 60").await;
    ok(
        &mut alice,
        "CREATE VIEW app.v6 AS SELECT nextval('public.r6') AS n",
    )
    .await;
    ok(&mut alice, "COMMIT").await;
    assert_eq!(one(&mut alice, "SELECT n FROM app.v6").await, "60");
    refused(&mut other, "DROP SEQUENCE public.r6", "2BP01").await;
}

/// Each spelling of a view's call of a sequence named with its schema that does not exist when the
/// view is made, with that sequence.
const LATE_SPELLINGS: [(&str, &str); 10] = [
    ("public.l1", "SELECT nextval('public.l1') AS n"),
    ("public.l2", "SELECT nextval(('public.l2')) AS n"),
    ("public.l3", "SELECT \"nextval\"('public.l3') AS n"),
    ("public.l4", "SELECT nextval('\"public\".\"l4\"') AS n"),
    (
        "public.l5",
        "SELECT nextval(CAST('public.l5' AS regclass)) AS n",
    ),
    ("public.l6", "SELECT nextval(('public.l6')::regclass) AS n"),
    ("public.l7", "SELECT setval('public.l7', 5) AS n"),
    ("public.l8", "SELECT currval('public.l8') AS n"),
    (
        "public.l9",
        "SELECT x.n FROM (SELECT nextval('public.l9') AS n) x",
    ),
    ("mal.l10", "SELECT nextval('mal.l10') AS n"),
];

/// A view that names a sequence with its schema, in any spelling, that no sequence had when the
/// view was made reads one made under that name later only when the view's owner, a superuser or
/// the role reading owns it: another role's is refused with `42501`, also in a schema the owner
/// named but another role owns, and also after a restart. A materialized view over such a name is
/// refused when it is made.
#[tokio::test]
async fn a_view_over_a_sequence_named_with_its_schema_before_it_exists_reads_no_other_roles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let engine = reopened(&path);
    let (mut alice, mut bob, _, mut mallory) = roles(&engine).await;
    all_ok(
        &mut mallory,
        &["CREATE SCHEMA mal", "GRANT USAGE ON SCHEMA mal TO PUBLIC"],
    )
    .await;
    for (i, (_, body)) in LATE_SPELLINGS.iter().enumerate() {
        all_ok(
            &mut alice,
            &[
                &format!("CREATE VIEW app.w{i} AS {body}"),
                &format!("GRANT SELECT ON app.w{i} TO PUBLIC"),
            ],
        )
        .await;
        refused(
            &mut alice,
            &format!("CREATE MATERIALIZED VIEW app.mw{i} AS {body}"),
            "42704",
        )
        .await;
    }
    all_ok(
        &mut alice,
        &[
            "CREATE VIEW app.wo AS SELECT nextval('public.lo') AS n",
            "GRANT SELECT ON app.wo TO PUBLIC",
        ],
    )
    .await;
    for (sequence, _) in LATE_SPELLINGS {
        all_ok(
            &mut mallory,
            &[
                &format!("CREATE SEQUENCE {sequence} START 9000"),
                &format!("GRANT USAGE, SELECT, UPDATE ON SEQUENCE {sequence} TO PUBLIC"),
            ],
        )
        .await;
    }
    sequence(&mut alice, "lo").await;
    for i in 0..LATE_SPELLINGS.len() {
        let read = format!("SELECT n FROM app.w{i}");
        refused(&mut bob, &read, "42501").await;
        refused(&mut alice, &read, "42501").await;
    }
    assert_eq!(one(&mut mallory, "SELECT n FROM app.w0").await, "9000");
    assert_eq!(one(&mut bob, "SELECT n FROM app.wo").await, "100");
    let mut root = open(&engine, wire_session::ROOT).await;
    ok(&mut root, "CHECKPOINT").await;
    drop((alice, bob, mallory, root));
    let_go(engine).await;
    let engine = reopened(&path);
    let mut bob = open(&engine, "bob").await;
    for i in 0..LATE_SPELLINGS.len() {
        refused(&mut bob, &format!("SELECT n FROM app.w{i}"), "42501").await;
    }
    ok(&mut bob, "SELECT n FROM app.wo").await;
}

/// The engine over `path` under the memory limits the server is given, opened as the server opens
/// it, with the lines it logged.
fn limited(
    path: &Path,
    resident: Option<u64>,
    txn: Option<u64>,
) -> (Arc<dyn StorageEngine>, Vec<String>) {
    let engine: Arc<dyn StorageEngine> = Arc::new(
        BtreeEngine::open(path)
            .expect("open")
            .with_max_txn_write_bytes(txn)
            .with_max_total_resident_bytes(resident),
    );
    let lines = open_as_the_server_does(&*engine);
    (engine, lines)
}

/// A database holding sequences opens under the smallest memory limits: this release writes
/// nothing as it opens one it has noted, and one an earlier release left holding sequences, where
/// the mark that this release noted it cannot be written under those limits, opens with a line
/// saying so, and is marked at the next open that can.
#[tokio::test]
async fn a_database_with_sequences_opens_under_the_smallest_memory_limits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let engine = reopened(&path);
    let mut root = open(&engine, wire_session::ROOT).await;
    all_ok(
        &mut root,
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE t (id SERIAL, x INT)",
            "INSERT INTO t (x) VALUES (1)",
        ],
    )
    .await;
    drop(root);
    let_go(engine).await;
    let limits = [(Some(1), None), (None, Some(40))];
    for (resident, txn) in limits {
        let (engine, lines) = limited(&path, resident, txn);
        assert!(lines.is_empty(), "{lines:?}");
        drop(engine);
    }
    // As a database an earlier release made holds its sequences: without the catalog of makers.
    let engine = reopened(&path);
    let makers = engine
        .lookup_table("nusadb_sequence_makers")
        .unwrap()
        .expect("the catalog of makers");
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.drop_table(txn, makers.id).unwrap();
    engine.commit(txn).unwrap();
    drop(engine);
    for (resident, txn) in limits {
        let (engine, lines) = limited(&path, resident, txn);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("could not mark the database as noted by this release"),
            "{lines:?}"
        );
        drop(engine);
    }
    let engine = reopened(&path);
    assert!(
        engine
            .lookup_table("nusadb_sequence_makers")
            .unwrap()
            .is_some()
    );
    drop(engine);
    let (engine, lines) = limited(&path, Some(1), None);
    assert!(lines.is_empty(), "{lines:?}");
    drop(engine);
}
