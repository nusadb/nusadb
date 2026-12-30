//! The sequences a view, materialized view, row-level security policy or column default reads, by
//! identity.
//!
//! Such a definition calls `nextval`, `currval` or `setval` by a name, which its text keeps. The
//! sequence that name found when the definition was made is noted with what tells it apart from
//! every other sequence ([`crate::analyzer::SequenceIdentity`]), whatever spelling the text used
//! (`'app.ids'`, `('app.ids')::regclass`, `"nextval"('ids')`). A `DROP SEQUENCE`, a `DROP SCHEMA`,
//! and the drop of the table or column that owns the sequence, are held up by that note, not by
//! what the text spells, and the definition reads that sequence and no other: one made later under
//! the name is refused (`42P01`).
//!
//! The note is a row of its own beside the record the definition already keeps, in the same
//! catalog, under the record's key followed by a NUL and the word `sequences` ([`note_key`]); a
//! column default's is in a catalog of its own ([`super::coldefault::DEFAULT_NOTES_CATALOG`]). A
//! release that predates it looks a record up by its exact key and skips a row it cannot read, so
//! it never reads the note; and nothing it writes touches the note, so a definition it replaces,
//! renames or drops leaves the note behind. The note therefore names the place of the row the
//! definition was stored in when it was written (the engine never gives a row's place to another),
//! and is read only while the definition is still in that row. A definition such a release made, or
//! made again, has no note, and is given one as this release next opens the database
//! ([`super::legacy_records`]).
//!
//! The engine's id of a sequence is not enough to tell it apart: once the engine has written a
//! checkpoint and opened again, it may give a new sequence the id a dropped one had. So each
//! sequence this release makes is recorded in a catalog of its own, [`MAKERS_CATALOG`], with the
//! transaction that made it, which no other transaction ever is (see
//! [`crate::analyzer::SequenceMark`]). A release that predates the catalog does not read it, makes
//! sequences without a row in it, and leaves the row of a sequence it drops behind; such a row is
//! read only while it names the sequence that holds its id now, and is removed as this release
//! opens the database.

use std::collections::HashMap;

use nusadb_core::StorageEngine;
use nusadb_core::TxnId;
use nusadb_core::engine::Tid;

use super::{delete_view_def, load_view_def, store_view_def, tid_text};
use crate::analyzer::SequenceIdentity;
use crate::ast;
use crate::error::Error;

/// The catalog that records, for the id of each sequence this release made, the transaction that
/// made it and the key it is filed under.
pub(super) const MAKERS_CATALOG: &str = "nusadb_sequence_makers";

/// The key of the row of [`MAKERS_CATALOG`] that says this release has opened the database as a
/// primary and noted the sequences of its definitions ([`mark_noted`]).
const NOTED_KEY: &str = "noted";

/// Note that this release has noted the sequences of the definitions of the database, as it opens
/// it: a definition found afterwards without a note was made or changed since by an earlier
/// release ([`record_legacy_definitions`]). Nothing is written where that is known already: once
/// the catalog of sequence makers exists, which this release alone keeps ([`noted_before`]), and in
/// a database where no sequence was ever made, which has nothing to note (one made later by this
/// release is recorded in that catalog).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn mark_noted(engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
    if engine.lookup_table_as_of(txn, MAKERS_CATALOG)?.is_none()
        && engine
            .lookup_table_as_of(txn, super::seqcatalog::SEQUENCE_CATALOG)?
            .is_some()
    {
        store_view_def(engine, txn, MAKERS_CATALOG, NOTED_KEY, "")?;
    }
    Ok(())
}

/// The key of the row of [`MAKERS_CATALOG`] for the sequence the engine gave the id `id`.
fn maker_key(id: u64) -> String {
    format!("#{id}#")
}

/// Record that `txn` made the sequence filed under `key`, to which the engine gave the id `id`.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn record_maker(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    id: u64,
) -> Result<(), Error> {
    store_view_def(
        engine,
        txn,
        MAKERS_CATALOG,
        &maker_key(id),
        &format!("{}#{key}", txn.0),
    )
}

/// Remove the record of the sequence with the id `id` from [`MAKERS_CATALOG`].
///
/// # Errors
/// Propagates storage errors.
pub(super) fn forget_maker(engine: &dyn StorageEngine, txn: TxnId, id: u64) -> Result<(), Error> {
    delete_view_def(engine, txn, MAKERS_CATALOG, &maker_key(id)).map(drop)
}

/// The transaction recorded as having made the sequence filed under `key` that holds the id `id`;
/// `0` when there is no such record (a sequence a release that predates the record made), or the
/// record is of another sequence that held the id before.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn made_by(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    id: u64,
) -> Result<u64, Error> {
    Ok(load_view_def(engine, txn, MAKERS_CATALOG, &maker_key(id))?
        .and_then(|text| {
            let (made, of) = text.split_once('#')?;
            (of == key).then(|| made.parse().ok()).flatten()
        })
        .unwrap_or(0))
}

/// Remove each row of [`MAKERS_CATALOG`] that does not name the sequence holding its id now: a
/// release that predates the catalog dropped that sequence. Run as the database opens.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn collect_makers(engine: &dyn StorageEngine, txn: TxnId) -> Result<usize, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, MAKERS_CATALOG)? else {
        return Ok(0);
    };
    let mut stale = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(id), ast::Value::Text(text)] =
            super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.as_slice()
            && id != NOTED_KEY
        {
            let id: Option<u64> = id
                .strip_prefix('#')
                .and_then(|id| id.strip_suffix('#'))
                .and_then(|id| id.parse().ok());
            let key = text.split_once('#').map(|(_, key)| key);
            let held = match (id, key) {
                (Some(id), Some(key)) => engine.lookup_sequence(key)?.map(|s| s.0) == Some(id),
                _ => false,
            };
            if !held {
                stale.push(tid);
            }
        }
    }
    drop(scan);
    let count = stale.len();
    for tid in stale {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(count)
}

/// Hold each sequence of `identities`, which a definition made now notes, shared until `txn` ends,
/// and make sure each is still the sequence noted: a `DROP SEQUENCE`, and a `CREATE SEQUENCE`, hold
/// the name exclusively until their transaction ends, so of a definition and the drop of a sequence
/// it notes, or one noting a sequence whose making has not committed, the one that comes second
/// fails with `40001`; and a sequence the definition found that is gone or made again since fails
/// it with `40001` too, to be made again over what its names find then. A definition is never left
/// noting a sequence dropped beside its making.
///
/// # Errors
/// `40001` as above; storage errors.
pub(super) fn hold(
    engine: &dyn StorageEngine,
    txn: TxnId,
    identities: &[SequenceIdentity],
) -> Result<(), Error> {
    hold_noted(engine, txn, identities, true)
}

/// [`hold`] for the note of a definition that moves with it, as it is renamed: a sequence noted
/// that this transaction already sees gone or made again is not held, as the definition refuses to
/// read it.
///
/// # Errors
/// `40001` while a sequence still noted is being dropped or made; storage errors.
pub(super) fn hold_moved(
    engine: &dyn StorageEngine,
    txn: TxnId,
    identities: &[SequenceIdentity],
) -> Result<(), Error> {
    hold_noted(engine, txn, identities, false)
}

fn hold_noted(
    engine: &dyn StorageEngine,
    txn: TxnId,
    identities: &[SequenceIdentity],
    made_now: bool,
) -> Result<(), Error> {
    let mut held = Vec::with_capacity(identities.len());
    for identity in identities {
        if made_now
            || super::sequence_id(engine, txn, &identity.schema, &identity.name)?
                == Some(identity.mark)
        {
            held.push(identity);
        }
    }
    if held.is_empty() {
        return Ok(());
    }
    for identity in &held {
        super::lock_sequence(
            engine,
            txn,
            &identity.schema,
            &identity.name,
            nusadb_core::engine::RowLockMode::Shared,
        )?;
    }
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    for identity in held {
        if super::sequence_id(engine, txn, &identity.schema, &identity.name)? != Some(identity.mark)
        {
            return Err(nusadb_core::Error::SerializationConflict { txn }.into());
        }
    }
    Ok(())
}

/// What follows a record's key in the key of its note.
const NOTE_SUFFIX: &str = "\u{0}sequences";

/// The key of the note of the definition whose record is kept under `key`.
pub(super) fn note_key(key: &str) -> String {
    format!("{key}{NOTE_SUFFIX}")
}

/// The record key whose note is kept under `key`; `None` for the key of a record.
pub(super) fn noted_key(key: &str) -> Option<&str> {
    key.strip_suffix(NOTE_SUFFIX)
}

/// What a definition notes of the sequences it reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Noted {
    /// Every sequence it reads by a name known when it was made.
    pub(super) identities: Vec<SequenceIdentity>,
    /// Those of them that neither the definition's owner nor a superuser owned as this release
    /// first gave the definition, made by an earlier release, its note: listed for review in
    /// `information_schema.nusadb_routine_foreign_reads`.
    pub(super) foreign: Vec<SequenceIdentity>,
}

impl Noted {
    /// A note of `identities`, none of them foreign.
    pub(super) const fn of(identities: Vec<SequenceIdentity>) -> Self {
        Self {
            identities,
            foreign: Vec::new(),
        }
    }

    /// Whether it notes the sequence `name` of `schema`.
    pub(super) fn names(&self, schema: &str, name: &str) -> bool {
        self.identity_of(schema, name).is_some()
    }

    /// What it notes the sequence `name` of `schema` as.
    pub(super) fn identity_of(
        &self,
        schema: &str,
        name: &str,
    ) -> Option<crate::analyzer::SequenceMark> {
        self.identities
            .iter()
            .find(|i| i.schema == schema && i.name == name)
            .map(|i| i.mark)
    }
}

/// The text of a note: the identities, then the foreign ones, each as
/// [`crate::analyzer::encode_identities`] writes them, then the place of the row the definition was
/// in when it was written.
fn encode(noted: &Noted, at: Tid) -> String {
    encode_note(noted, &tid_text(at))
}

/// The text of a note of `noted` for the definition at the place `at` names, for a catalog of
/// another shape ([`super::coldefault`]), which names it its own way.
pub(super) fn encode_note(noted: &Noted, at: &str) -> String {
    let mut out = crate::analyzer::encode_identities(&noted.identities);
    out.push_str(&crate::analyzer::encode_identities(&noted.foreign));
    out.push_str(at);
    out
}

/// The note and the place [`encode`] wrote, or `None` for other text.
fn decode(text: &str) -> Option<(Noted, &str)> {
    let (identities, rest) = crate::analyzer::decode_identities(text)?;
    let (foreign, at) = crate::analyzer::decode_identities(rest)?;
    Some((
        Noted {
            identities,
            foreign,
        },
        at,
    ))
}

/// The note `text` holds, if it was written for the definition in the row at `at`.
pub(super) fn read(text: &str, at: Option<Tid>) -> Option<Noted> {
    read_at(text, at.map(tid_text).as_deref())
}

/// [`read`], for the row at the place `at` names as [`tid_text`] writes it.
pub(super) fn read_at(text: &str, at: Option<&str>) -> Option<Noted> {
    let (noted, written_at) = decode(text)?;
    (at == Some(written_at)).then_some(noted)
}

/// The record `catalog` keeps under `key` and the text of its note, unread ([`read`]), in one pass
/// over the catalog.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn load_with_record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
) -> Result<(Option<String>, Option<String>), Error> {
    let (record, note) = load_with_record_at(engine, txn, catalog, key)?;
    Ok((record.map(|(_, record)| record), note))
}

/// A record with the place of its row, and the text of its note ([`load_with_record_at`]).
pub(super) type RecordAndNote = (Option<(Tid, String)>, Option<String>);

/// [`load_with_record`], with the place of the record's row.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn load_with_record_at(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
) -> Result<RecordAndNote, Error> {
    let (mut record, mut note) = (None, None);
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok((record, note));
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, key) {
            continue;
        }
        if let [ast::Value::Text(name), ast::Value::Text(text)] =
            super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.as_slice()
        {
            if name == key {
                record = Some((tid, text.clone()));
            } else if noted_key(name) == Some(key) {
                note = Some(text.clone());
            }
            if record.is_some() && note.is_some() {
                break;
            }
        }
    }
    Ok((record, note))
}

/// Keep `noted` for the definition whose record in `catalog` is kept under `key` and which is
/// stored in the row at `at`, replacing any note it had, and hold each sequence it notes against
/// its drop until the transaction ends ([`hold`]).
///
/// # Errors
/// `40001` while a sequence it notes is being dropped; storage errors.
pub(super) fn store(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
    noted: &Noted,
    at: Tid,
) -> Result<(), Error> {
    hold(engine, txn, &noted.identities)?;
    store_view_def(engine, txn, catalog, &note_key(key), &encode(noted, at))
}

/// [`store`] for a definition whose note the caller has removed already, with its other rows of
/// `catalog`, so that no row of the note is looked for.
///
/// # Errors
/// `40001` while a sequence it notes is being dropped; storage errors.
pub(super) fn store_new(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
    noted: &Noted,
    at: Tid,
) -> Result<(), Error> {
    hold(engine, txn, &noted.identities)?;
    super::insert_view_def(engine, txn, catalog, &note_key(key), &encode(noted, at)).map(drop)
}

/// [`store`] for a note that moves with its definition, held as [`hold_moved`] holds it.
///
/// # Errors
/// `40001` while a sequence it notes is being dropped; storage errors.
pub(super) fn store_moved(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
    noted: &Noted,
    at: Tid,
) -> Result<(), Error> {
    hold_moved(engine, txn, &noted.identities)?;
    store_view_def(engine, txn, catalog, &note_key(key), &encode(noted, at))
}

/// What the definition whose record in `catalog` is kept under `key`, and which is stored in the
/// row at `at`, notes of its sequences; `None` when it has no note written for that row.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn load(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
    at: Option<Tid>,
) -> Result<Option<Noted>, Error> {
    Ok(load_view_def(engine, txn, catalog, &note_key(key))?.and_then(|text| read(&text, at)))
}

/// Remove the note of the definition whose record in `catalog` is kept under `key`.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn forget(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
) -> Result<(), Error> {
    delete_view_def(engine, txn, catalog, &note_key(key)).map(drop)
}

/// Move the note of the definition whose record in `catalog` was kept under `old` and stored in the
/// row at `old_at` to `new`, where it is stored in the row at `new_at` now. A note written for
/// another row is dropped.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rename(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    (old, old_at): (&str, Option<Tid>),
    (new, new_at): (&str, Option<Tid>),
) -> Result<(), Error> {
    let noted = load(engine, txn, catalog, old, old_at)?;
    forget(engine, txn, catalog, old)?;
    forget(engine, txn, catalog, new)?;
    if let (Some(noted), Some(at)) = (noted, new_at) {
        store_moved(engine, txn, catalog, new, &noted, at)?;
    }
    Ok(())
}

/// The text of every note `catalog` holds, by the key of the record it was written beside, unread
/// ([`read`] checks it against the row it was written for).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn all(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
) -> Result<HashMap<String, String>, Error> {
    let mut out = HashMap::new();
    for row in super::ddl::scan_text_catalog(engine, txn, catalog, &[2])? {
        if let [key, text] = row.as_slice()
            && let Some(record) = noted_key(key)
        {
            out.insert(record.to_owned(), text.clone());
        }
    }
    Ok(out)
}

/// Give every view, materialized view, row-level security policy and column default an earlier
/// release made, or made again, its note of the sequences it names by identity, as the database
/// opens ([`super::legacy_records::record_legacy_routines`]). Each text is analyzed as that release
/// read it: under the names its record binds, with the default path, `"$user", public`, read for its
/// owner, for any other name (the recorded path of a materialized view; a policy without a record,
/// and a column default, in the default schema, a default's name first in its table's schema). What
/// each sequence name finds then is trusted, as the definition read it before the upgrade; one that
/// neither the definition's owner nor a superuser owns is kept, listed in
/// `information_schema.nusadb_routine_foreign_reads`, and reported by a line. A text that does not
/// analyze is given no note and is held by its text. Opening again finds nothing left to do.
///
/// Once this release has noted the sequences of a database (`revisited`, [`noted_before`]), a
/// definition found without a note for its row was made, replaced, renamed or changed since by an
/// earlier release: each sequence it reads now is reported by a line, and listed when another role
/// owns it, however the definition names it ([`noted_for`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn record_legacy_definitions(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
) -> Result<Vec<String>, Error> {
    let mut lines = Vec::new();
    record_legacy_views(engine, txn, revisited, &mut lines)?;
    record_legacy_matviews(engine, txn, revisited, &mut lines)?;
    record_legacy_policies(engine, txn, revisited, &mut lines)?;
    record_legacy_defaults(engine, txn, revisited, &mut lines)?;
    collect_notes(engine, txn)?;
    Ok(lines)
}

/// Whether this release has noted the sequences of the database before: it opened it as a
/// primary ([`mark_noted`]), recorded who made a sequence, or kept a note of a definition. Read as
/// the database opens, before anything is noted.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn noted_before(engine: &dyn StorageEngine, txn: TxnId) -> Result<bool, Error> {
    if engine.lookup_table_as_of(txn, MAKERS_CATALOG)?.is_some() {
        return Ok(true);
    }
    for catalog in [
        super::VIEW_PATH_CATALOG,
        super::MATVIEW_TYPES_CATALOG,
        super::POLICY_BINDINGS_CATALOG,
    ] {
        if !all(engine, txn, catalog)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(!super::coldefault::noted_columns(engine, txn)?.is_empty())
}

/// Remove each note no definition is in the row of any more: a release that predates the notes
/// dropped the definition, or changed it into one that is not noted again (its text no longer
/// analyzes, or names no sequence). Run after the definitions are noted.
///
/// # Errors
/// Propagates storage errors.
fn collect_notes(engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
    for (catalog, places_of) in [
        (super::VIEW_PATH_CATALOG, super::VIEW_CATALOG),
        (super::MATVIEW_TYPES_CATALOG, super::MATVIEW_CATALOG),
        (
            super::POLICY_BINDINGS_CATALOG,
            super::POLICY_BINDINGS_CATALOG,
        ),
    ] {
        let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
            continue;
        };
        let places = row_places(engine, txn, places_of)?;
        let mut stale = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            if let [ast::Value::Text(key), ast::Value::Text(text)] =
                super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.as_slice()
                && let Some(record) = noted_key(key)
                && read_at(text, places.get(record).map(String::as_str)).is_none()
            {
                stale.push(tid);
            }
        }
        drop(scan);
        for tid in stale {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    super::coldefault::collect_default_notes(engine, txn).map(drop)
}

/// The note of `found`, the sequences a definition (`label`, as a message names it) was found
/// naming, with each it names by its name alone that neither `owner`, the owner of its `owned`
/// (`view`, `table`), nor a superuser owns marked foreign and reported in `lines`. A sequence it
/// names with its schema is the one it asked for, whoever owns it.
///
/// A definition an earlier release made or changed since this release noted the database
/// (`changed`) is reported in `lines` with each sequence it reads now, and each of them that
/// neither `owner` nor a superuser owns is marked foreign, however the definition names it: the
/// sequence it was made over may have been dropped and made again by someone else in between.
/// What a line about a sequence of `other` that a definition reads says, after the sequence: that
/// neither the owner of the definition's `owned` (`view`, `table`) nor a superuser owns it, and
/// where it is listed.
fn foreign_clause(other: &str, owned: &str) -> String {
    format!(
        ", which {other} owns, not the owner of the {owned}; it is listed in \
         information_schema.nusadb_routine_foreign_reads"
    )
}

/// The line reporting that `label`, made or changed by an earlier release since this release
/// noted the database, reads the sequence `name` of `schema` now, with `foreign` after it
/// ([`foreign_clause`]) when another role owns it.
fn revisited_line(label: &str, (schema, name): (&str, &str), foreign: Option<&str>) -> String {
    format!(
        "{label} was made or changed by an earlier release since this release noted the sequences \
         it reads; it now reads the sequence {schema}.{name}{}",
        foreign.unwrap_or_default()
    )
}

/// Report `label`, a routine, a trigger action or a trigger condition an earlier release made or
/// changed since this release noted the database, reading the sequence `name` of `schema` now: a
/// line in `lines`, which says so when neither `owner` nor a superuser owns it, the owner of its
/// `owned` (`routine`, `table`). Gives whether another role owns it, so it is listed for review.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn revisited_read(
    engine: &dyn StorageEngine,
    txn: TxnId,
    (schema, name): (&str, &str),
    (owner, owned): (&str, &str),
    label: &str,
    lines: &mut Vec<String>,
) -> Result<bool, Error> {
    let other = super::legacy_records::foreign_owner(
        engine,
        txn,
        ast::ObjectKind::Sequence,
        &super::function::routine_key(schema, name),
        owner,
    )?;
    let foreign = other.as_ref().map(|other| foreign_clause(other, owned));
    lines.push(revisited_line(label, (schema, name), foreign.as_deref()));
    Ok(other.is_some())
}

fn noted_for(
    engine: &dyn StorageEngine,
    txn: TxnId,
    found: &crate::analyzer::NameBindings,
    (owner, owned): (&str, &str),
    (label, changed): (&str, bool),
    lines: &mut Vec<String>,
) -> Result<Noted, Error> {
    let mut noted = Noted::of(found.identities().to_vec());
    for identity in &noted.identities {
        let alone = found.sequence_schema(&identity.name) == Some(identity.schema.as_str());
        if !alone && !changed {
            continue;
        }
        let other = super::legacy_records::foreign_owner(
            engine,
            txn,
            ast::ObjectKind::Sequence,
            &super::function::routine_key(&identity.schema, &identity.name),
            owner,
        )?;
        let foreign = other.as_ref().map(|other| foreign_clause(other, owned));
        if changed {
            lines.push(revisited_line(
                label,
                (&identity.schema, &identity.name),
                foreign.as_deref(),
            ));
        } else if let Some(foreign) = &foreign {
            lines.push(format!(
                "{label} reads the sequence {}.{}{foreign}",
                identity.schema, identity.name
            ));
        }
        if other.is_some() {
            noted.foreign.push(identity.clone());
        }
    }
    Ok(noted)
}

/// The catalog a definition of `owner` an earlier release made is analyzed under: `path`, or the
/// default path read for `owner`.
fn legacy_catalog<'a>(
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    owner: &str,
    path: Option<Vec<String>>,
) -> Result<super::ExecCatalog<'a>, Error> {
    let path = match path {
        Some(path) => path,
        None => super::function::default_names_for(engine, txn, owner)?.path,
    };
    Ok(super::ExecCatalog::for_stored_definition(
        engine,
        txn,
        crate::BOOTSTRAP_SUPERUSER.to_owned(),
        path,
    ))
}

/// [`record_legacy_definitions`] for the plain views.
fn record_legacy_views(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
    lines: &mut Vec<String>,
) -> Result<(), Error> {
    let Some(views) = engine.lookup_table_as_of(txn, super::VIEW_CATALOG)? else {
        return Ok(());
    };
    let records = super::view_bindings(engine, txn)?;
    // A view with a note written for another row was changed since by an earlier release.
    let notes = all(engine, txn, super::VIEW_PATH_CATALOG)?;
    let mut pending = Vec::new();
    let mut scan = engine.scan(txn, views.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        // A view kept without a record (made before records were kept, or over a temporary
        // table) is held by its text.
        if let [ast::Value::Text(key), ast::Value::Text(def)] =
            super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.as_slice()
            && records.get(key).is_some_and(|r| !r.identities_noted())
        {
            pending.push((tid, key.clone(), def.clone()));
        }
    }
    drop(scan);
    for (at, key, def) in pending {
        let (schema, _) = crate::analyzer::split_qualified(&key);
        if schema.is_some_and(|s| s.starts_with(crate::TEMP_SCHEMA_PREFIX)) {
            continue;
        }
        let owner = crate::rbac::object_owner(
            engine,
            txn,
            ast::ObjectKind::Table,
            &super::ownership::view_object(&key),
        )?;
        let catalog = legacy_catalog(engine, txn, &owner, None)?;
        let text = crate::analyzer::StoredText::Query {
            sql: &def,
            names: records.get(&key).cloned(),
        };
        let Some(found) = crate::analyzer::stored_sequences(text, &catalog) else {
            continue;
        };
        let label = format!("view {key}");
        let changed = revisited || notes.contains_key(&key);
        let noted = noted_for(
            engine,
            txn,
            &found,
            (&owner, "view"),
            (&label, changed),
            lines,
        )?;
        store(engine, txn, super::VIEW_PATH_CATALOG, &key, &noted, at)?;
    }
    Ok(())
}

/// [`record_legacy_definitions`] for the materialized views.
fn record_legacy_matviews(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
    lines: &mut Vec<String>,
) -> Result<(), Error> {
    let Some(matviews) = engine.lookup_table_as_of(txn, super::MATVIEW_CATALOG)? else {
        return Ok(());
    };
    let notes = all(engine, txn, super::MATVIEW_TYPES_CATALOG)?;
    let mut pending = Vec::new();
    let mut scan = engine.scan(txn, matviews.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(key), ast::Value::Text(def)] =
            super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.as_slice()
            && notes
                .get(key)
                .and_then(|text| read(text, Some(tid)))
                .is_none()
        {
            pending.push((tid, key.clone(), def.clone()));
        }
    }
    drop(scan);
    for (at, key, def) in pending {
        let (schema, name) = super::matview_parts(engine, txn, &key)?;
        let owner = crate::rbac::object_owner(
            engine,
            txn,
            ast::ObjectKind::Table,
            &format!("{schema}.{name}"),
        )?;
        let bound = match super::matview_table(engine, txn, &key)? {
            Some(table) => super::matview_tables::load(engine, txn, table.id)?,
            None => None,
        };
        let path = super::matview_search_path(engine, txn, &key)?;
        let functions = super::routine_deps::recorded_names(
            engine,
            txn,
            super::routine_deps::Kind::MaterializedView,
            "",
            "",
            &key,
        )?
        .with_types_of(&super::matview_types(engine, txn, &key)?);
        let mut catalog = legacy_catalog(engine, txn, &owner, Some(path))?.binding(functions);
        if let Some(bound) = bound {
            catalog = catalog.reading(bound);
        }
        let text = crate::analyzer::StoredText::Query {
            sql: &def,
            names: None,
        };
        let Some(found) = crate::analyzer::stored_sequences(text, &catalog) else {
            continue;
        };
        let label = format!("materialized view {key}");
        let changed = revisited || notes.contains_key(&key);
        let noted = noted_for(
            engine,
            txn,
            &found,
            (&owner, "materialized view"),
            (&label, changed),
            lines,
        )?;
        store(engine, txn, super::MATVIEW_TYPES_CATALOG, &key, &noted, at)?;
        // A sequence it names by a name alone is bound to the one that name found, as for a view
        // made now, so that a refresh never looks the name up again.
        if !found.sequences().is_empty() {
            let kept = super::matview_types(engine, txn, &key)?;
            super::store_matview_types(
                engine,
                txn,
                &key,
                &kept.with_types_of(&found.types_and_sequences()),
            )?;
        }
    }
    Ok(())
}

/// [`record_legacy_definitions`] for the row-level security policies.
fn record_legacy_policies(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
    lines: &mut Vec<String>,
) -> Result<(), Error> {
    // Every record and note, read in one pass.
    let (mut records, mut notes) = (HashMap::new(), HashMap::new());
    if let Some(cat) = engine.lookup_table_as_of(txn, super::POLICY_BINDINGS_CATALOG)? {
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            if let [ast::Value::Text(key), ast::Value::Text(text)] =
                super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.as_slice()
            {
                if let Some(record) = noted_key(key) {
                    notes.insert(record.to_owned(), text.clone());
                } else {
                    records.insert(key.clone(), (tid, text.clone()));
                }
            }
        }
    }
    for (schema, table, policy) in super::all_policies(engine, txn)? {
        let key = super::policy_binding_key(&schema, &table, &policy.name);
        let record = records.get(&key);
        let at = record.map(|(at, _)| *at);
        let names = record.and_then(|(_, record)| super::policy_record_bindings(record, &policy));
        // A policy kept without a record (made before records were kept) has no row a note could
        // be written for, and is held by its text.
        let (Some(at), Some(_)) = (at, names.as_ref()) else {
            continue;
        };
        if notes
            .get(&key)
            .and_then(|text| read(text, Some(at)))
            .is_some()
        {
            continue;
        }
        let Some(on) = engine.lookup_table_as_of_in(txn, &schema, &table)? else {
            continue;
        };
        let owner = crate::rbac::object_owner(
            engine,
            txn,
            ast::ObjectKind::Table,
            &format!("{schema}.{table}"),
        )?;
        let catalog = legacy_catalog(engine, txn, &owner, None)?;
        let mut found = crate::analyzer::NameBindings::default();
        let mut analyzed = true;
        for sql in [policy.using.as_deref(), policy.check.as_deref()]
            .into_iter()
            .flatten()
        {
            let text = crate::analyzer::StoredText::Policy {
                sql,
                table: &on,
                names: names.clone(),
            };
            match crate::analyzer::stored_sequences(text, &catalog) {
                Some(more) => found = found.merged(&more),
                None => analyzed = false,
            }
        }
        if !analyzed {
            continue;
        }
        let label = format!(
            "policy {} on table {}",
            policy.name,
            crate::analyzer::qualified_display(&schema, &table)
        );
        let changed = revisited || notes.contains_key(&key);
        let noted = noted_for(
            engine,
            txn,
            &found,
            (&owner, "table"),
            (&label, changed),
            lines,
        )?;
        store(
            engine,
            txn,
            super::POLICY_BINDINGS_CATALOG,
            &key,
            &noted,
            at,
        )?;
    }
    Ok(())
}

/// [`record_legacy_definitions`] for the column defaults.
fn record_legacy_defaults(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
    lines: &mut Vec<String>,
) -> Result<(), Error> {
    let defaults = super::coldefault::all_defaults_noted(engine, txn)?;
    // A default with a note written for another row was changed since by an earlier release.
    let had_notes = super::coldefault::noted_columns(engine, txn)?;
    for (table, column, sql, noted) in defaults {
        if noted.is_some() {
            continue;
        }
        let Some(found) =
            super::coldefault::default_identities(&table, &column, &sql, engine, txn)?
        else {
            continue;
        };
        let (schema, name) = crate::analyzer::split_qualified(&table);
        let schema = schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA);
        let owner = crate::rbac::object_owner(
            engine,
            txn,
            ast::ObjectKind::Table,
            &format!("{schema}.{name}"),
        )?;
        let label = format!("default of column {column} of table {schema}.{name}");
        let changed = revisited || had_notes.contains(&(table.clone(), column.clone()));
        let noted = noted_for(
            engine,
            txn,
            &found,
            (&owner, "table"),
            (&label, changed),
            lines,
        )?;
        super::coldefault::note_default(&table, &column, &noted, engine, txn)?;
    }
    Ok(())
}

/// A definition that reads, by a name alone, a sequence of another role it was bound to as this
/// release first opened a database an earlier release wrote ([`Noted::foreign`]): its kind as
/// `information_schema.nusadb_routine_foreign_reads` names it, its schema, its name, the table it
/// belongs to (a policy's, a default's), and the sequences.
pub(super) struct ForeignRead {
    pub(super) kind: &'static str,
    pub(super) schema: String,
    pub(super) name: String,
    pub(super) table: Option<String>,
    pub(super) reads: String,
}

/// The sequences of `noted` it was bound to that another role owns, as the listing names them.
fn foreign_text(noted: &Noted) -> Option<String> {
    (!noted.foreign.is_empty()).then(|| {
        noted
            .foreign
            .iter()
            .map(|i| format!("sequence {}.{}", i.schema, i.name))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// The places of the rows of `catalog`, by key, as [`tid_text`] writes them.
fn row_places(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
) -> Result<HashMap<String, String>, Error> {
    let mut out = HashMap::new();
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(out);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let Some(ast::Value::Text(key)) =
            super::row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?.first()
        {
            out.insert(key.clone(), tid_text(tid));
        }
    }
    Ok(out)
}

/// Every view, materialized view, policy and column default whose note lists sequences of other
/// roles it was bound to ([`ForeignRead`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn foreign_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<ForeignRead>, Error> {
    let mut out = Vec::new();
    for (catalog, places_of, kind) in [
        (super::VIEW_PATH_CATALOG, super::VIEW_CATALOG, "VIEW"),
        (
            super::MATVIEW_TYPES_CATALOG,
            super::MATVIEW_CATALOG,
            "MATERIALIZED VIEW",
        ),
    ] {
        let notes = all(engine, txn, catalog)?;
        if notes.is_empty() {
            continue;
        }
        let places = row_places(engine, txn, places_of)?;
        for (key, text) in notes {
            let Some(reads) = read_at(&text, places.get(&key).map(String::as_str))
                .as_ref()
                .and_then(foreign_text)
            else {
                continue;
            };
            let (schema, name) = if kind == "VIEW" {
                let (schema, name) = crate::analyzer::split_qualified(&key);
                (
                    schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned(),
                    name.to_owned(),
                )
            } else {
                super::matview_parts(engine, txn, &key)?
            };
            out.push(ForeignRead {
                kind,
                schema,
                name,
                table: None,
                reads,
            });
        }
    }
    let notes = all(engine, txn, super::POLICY_BINDINGS_CATALOG)?;
    if !notes.is_empty() {
        let places = row_places(engine, txn, super::POLICY_BINDINGS_CATALOG)?;
        for (key, text) in notes {
            let Some(reads) = read_at(&text, places.get(&key).map(String::as_str))
                .as_ref()
                .and_then(foreign_text)
            else {
                continue;
            };
            let mut parts = key.splitn(3, '\t');
            if let (Some(schema), Some(table), Some(policy)) =
                (parts.next(), parts.next(), parts.next())
            {
                out.push(ForeignRead {
                    kind: "POLICY",
                    schema: schema.to_owned(),
                    name: policy.to_owned(),
                    table: Some(table.to_owned()),
                    reads,
                });
            }
        }
    }
    for (table, column, _, noted) in super::coldefault::all_defaults_noted(engine, txn)? {
        let Some(reads) = noted.as_ref().and_then(foreign_text) else {
            continue;
        };
        let (schema, name) = crate::analyzer::split_qualified(&table);
        out.push(ForeignRead {
            kind: "COLUMN DEFAULT",
            schema: schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned(),
            name: column,
            table: Some(name.to_owned()),
            reads,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use nusadb_core::engine::Tid;
    use nusadb_core::{PageId, SlotIdx};

    use super::{Noted, decode, encode, note_key, noted_key, read};
    use crate::analyzer::{SequenceIdentity, SequenceMark};

    #[test]
    fn a_note_reads_back_for_the_row_it_was_written_for_alone() {
        let one = |schema: &str, name: &str, id| SequenceIdentity {
            schema: schema.to_owned(),
            name: name.to_owned(),
            mark: SequenceMark { id, made: id * 10 },
        };
        let noted = Noted {
            identities: vec![one("app", "ids", 7), one("public", "o:d\u{1}d", 12)],
            foreign: vec![one("app", "ids", 7)],
        };
        let at = Tid {
            page: PageId(3),
            slot: SlotIdx(4),
        };
        let other = Tid {
            page: PageId(3),
            slot: SlotIdx(5),
        };
        let text = encode(&noted, at);
        assert_eq!(decode(&text), Some((noted.clone(), "3.4")));
        assert_eq!(read(&text, Some(at)), Some(noted));
        assert_eq!(read(&text, Some(other)), None);
        assert_eq!(read(&text, None), None);
        assert_eq!(
            read(&encode(&Noted::default(), at), Some(at)),
            Some(Noted::default())
        );
        assert!(decode("nextval('app.ids')").is_none());
        assert_eq!(noted_key(&note_key("app.v")), Some("app.v"));
        assert_eq!(noted_key("app.v"), None);
    }
}
