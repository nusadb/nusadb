//! The names a stored definition reads, bound to what they resolved to when it was made.
//!
//! A view keeps its body as text and is analyzed again wherever it is read; a materialized view's
//! body is analyzed again at every refresh, a row-level security policy's predicate at every
//! statement it filters. When such a definition is made, the schema each unqualified relation name
//! of it resolved to (a table, a view, a materialized view), the schema each sequence a
//! `nextval` / `currval` / `setval` literal names resolved to, the schema of each function it
//! calls by an unqualified name, and the schema of each user-defined type it names by an
//! unqualified name outside the default schema are recorded with it
//! ([`NameBindings`]), and it is analyzed under [`Bound`] wherever it is used: an unqualified name
//! means that schema's object of that name and nothing else. The search path and the temporary
//! objects of the session using it play no part, so another role cannot put a relation of its own
//! in front of the one the definition read; and a name whose object was dropped since is not found
//! (`42P01`), never answered by another schema's object of that name. Everything else, privileges
//! and row-level security among it, is the wrapped catalog's answer. A definition an earlier release
//! made has no record: its relation names are read as they always were, and its function and type
//! names mean the default schema's functions and types, the only ones it could name. A type name
//! the record does not hold is the default schema's type in any definition read under [`Bound`].
//!
//! The record is the definition's own: the body of a routine the definition calls resolves its
//! names by the routine's record ([`RoutineNames`]), wherever it is called from.
//!
//! A routine, and a trigger's action statement, keeps the schemas of the search path in force when
//! it was made and the [`NameBindings`] its names resolved to then, a type of the default schema
//! included ([`NameBindings::bind_type_in_body`]). Its body is analyzed under
//! [`Bound::routine_body`]: a name the record binds means that schema's object and nothing else,
//! and any other name is looked up in the kept path alone. The search path of the
//! session calling it never decides what it reads, and neither do the session's temporary objects,
//! except that a procedure looks in the session's temporary schema after the kept path, for a
//! temporary table it makes itself. A routine an earlier release made has no record and resolves
//! as if made under the default path, `"$user", public`, with its owner as `$user`.

use std::sync::Arc;

use nusadb_core::TableSchema;

use super::{BodyReads, Catalog, FunctionDef, IndexInfo, PolicyDef, PruneConstraint, ReadKind};
use crate::ast::{ObjectKind, Privilege, TriggerEvent};
use crate::error::Error;

/// What the unqualified names of a stored definition were bound to when it was made.
///
/// Per name, the schema of the relation, sequence, function and user-defined type it resolved to.
/// A type of the default schema is not recorded: a type name the record does not hold means that
/// schema's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameBindings {
    relations: Vec<(String, String)>,
    sequences: Vec<(String, String)>,
    functions: Vec<(String, String)>,
    types: Vec<(String, String)>,
    /// Each sequence the definition calls a sequence function on by a name known when it was made,
    /// whatever its spelling, with what tells it apart from every other ([`SequenceIdentity`]). Never
    /// part of [`Self::encode`], whose text a release that predates it reads: a record keeps it
    /// apart ([`encode_identities`]) and the catalog adapter puts it back when it reads the record.
    identities: Vec<SequenceIdentity>,
    /// Whether [`Self::identities`] is what a note kept.
    ///
    /// A note lists every sequence the definition names by a name known when it was made, so a
    /// sequence it does not list is one it does not read.
    noted: bool,
}

/// One sequence a stored definition reads by a name known when it was made.
///
/// The definition calls `nextval`, `currval` or `setval` on it, and reads that sequence and no
/// other: a sequence made later under the name has another [`SequenceMark`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceIdentity {
    /// The schema of the sequence.
    pub schema: String,
    /// The name of the sequence in its schema.
    pub name: String,
    /// What tells the sequence apart from every other one.
    pub mark: SequenceMark,
}

/// What tells one sequence apart from every other.
///
/// The engine's id alone does not: an id a dropped sequence had can be given again after a
/// checkpoint and a restart. The transaction that made the sequence is never another's, and no
/// two sequences made by one transaction share an id, so the two together are never given twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SequenceMark {
    /// The id the engine gave the sequence.
    pub id: u64,
    /// The transaction recorded as having made it; `0` for a sequence with no such record.
    pub made: u64,
}

/// The letter [`encode_identities`] writes before each sequence, the one a routine record writes the
/// kind of a sequence it reached as.
const IDENTITY_LETTER: char = 's';

/// `identities` as text, ended by a NUL.
///
/// Each is the letter `s`, its schema and its name, each written as its byte length, a colon, and
/// the bytes, then its id, a slash and the transaction that made it; the whole is written as its
/// byte length, a colon, and the bytes, the way a routine record writes the objects it reached.
#[must_use]
pub fn encode_identities(identities: &[SequenceIdentity]) -> String {
    let parts: Vec<String> = identities
        .iter()
        .map(|i| {
            let mut part = String::from(IDENTITY_LETTER);
            push_parts(&mut part, [&i.schema, &i.name]);
            part.push_str(&i.mark.id.to_string());
            part.push('/');
            part.push_str(&i.mark.made.to_string());
            part
        })
        .collect();
    let mut out = String::new();
    push_parts(&mut out, &parts);
    out.push('\u{0}');
    out
}

/// The identities [`encode_identities`] wrote at the start of `text`, and what follows them; `None`
/// for text it did not write.
#[must_use]
pub fn decode_identities(text: &str) -> Option<(Vec<SequenceIdentity>, &str)> {
    let (parts, rest) = read_parts(text)?;
    let identities = parts
        .iter()
        .map(|part| {
            let mut rest = part.strip_prefix(IDENTITY_LETTER)?;
            let mut text = || -> Option<String> {
                let (len, tail) = rest.split_once(':')?;
                let len: usize = len.parse().ok()?;
                let value = tail.get(..len)?.to_owned();
                rest = tail.get(len..)?;
                Some(value)
            };
            let (schema, name) = (text()?, text()?);
            let (id, made) = rest.split_once('/')?;
            Some(SequenceIdentity {
                schema,
                name,
                mark: SequenceMark {
                    id: id.parse().ok()?,
                    made: made.parse().ok()?,
                },
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((identities, rest))
}

impl NameBindings {
    /// Each unqualified relation name bound, with the schema it was bound to, as `(name, schema)`.
    #[must_use]
    pub fn relations(&self) -> &[(String, String)] {
        &self.relations
    }

    /// Each unqualified sequence name bound, with the schema it was bound to, as `(name, schema)`.
    #[must_use]
    pub fn sequences(&self) -> &[(String, String)] {
        &self.sequences
    }

    /// Each unqualified function name bound, with the schema it was bound to, as
    /// `(name, schema)`.
    #[must_use]
    pub fn functions(&self) -> &[(String, String)] {
        &self.functions
    }

    /// The schema the unqualified relation `name` was bound to, if it was.
    #[must_use]
    pub fn relation_schema(&self, name: &str) -> Option<&str> {
        Self::find(&self.relations, name)
    }

    /// The schema the unqualified sequence `name` was bound to, if it was.
    #[must_use]
    pub fn sequence_schema(&self, name: &str) -> Option<&str> {
        Self::find(&self.sequences, name)
    }

    /// The schema the unqualified function `name` was bound to, if it was.
    #[must_use]
    pub fn function_schema(&self, name: &str) -> Option<&str> {
        Self::find(&self.functions, name)
    }

    /// The schema the unqualified type `name` was bound to, if it was bound outside the default
    /// schema.
    #[must_use]
    pub fn type_schema(&self, name: &str) -> Option<&str> {
        Self::find(&self.types, name)
    }

    /// Whether the record binds any type name.
    #[must_use]
    pub const fn binds_types(&self) -> bool {
        !self.types.is_empty()
    }

    /// Each sequence the definition names by a name known when it was made, with its identity
    /// ([`SequenceIdentity`]).
    #[must_use]
    pub fn identities(&self) -> &[SequenceIdentity] {
        &self.identities
    }

    /// What the record notes the sequence `name` of `schema` as, if it names it.
    #[must_use]
    pub fn identity_of(&self, schema: &str, name: &str) -> Option<SequenceMark> {
        self.identities
            .iter()
            .find(|i| i.schema == schema && i.name == name)
            .map(|i| i.mark)
    }

    /// These bindings with the sequences `identities` names put back, as a record keeps them apart
    /// from the bindings ([`encode_identities`]).
    #[must_use]
    pub fn with_identities(mut self, identities: Vec<SequenceIdentity>) -> Self {
        self.identities = identities;
        self.noted = true;
        self
    }

    /// Whether the sequences it notes by identity ([`Self::identities`]) are every one the
    /// definition names by a name known when it was made, as a note kept them.
    #[must_use]
    pub const fn identities_noted(&self) -> bool {
        self.noted
    }

    /// Note the sequence `name` of `schema` as `mark`, unless it is noted already.
    pub(crate) fn note_identity(&mut self, schema: &str, name: &str, mark: SequenceMark) {
        if self.identity_of(schema, name).is_none() {
            self.identities.push(SequenceIdentity {
                schema: schema.to_owned(),
                name: name.to_owned(),
                mark,
            });
        }
    }

    fn find<'a>(entries: &'a [(String, String)], name: &str) -> Option<&'a str> {
        entries
            .iter()
            .find(|(bound, _)| bound == name)
            .map(|(_, schema)| schema.as_str())
    }

    /// The function and type bindings alone, with the sequences noted by identity: what a
    /// definition whose relations are recorded another way keeps of its names.
    #[must_use]
    pub fn functions_only(&self) -> Self {
        Self {
            functions: self.functions.clone(),
            types: self.types.clone(),
            identities: self.identities.clone(),
            noted: self.noted,
            ..Self::default()
        }
    }

    /// The sequence bindings alone, with the sequences noted by identity.
    #[must_use]
    pub fn sequences_only(&self) -> Self {
        Self {
            sequences: self.sequences.clone(),
            identities: self.identities.clone(),
            noted: self.noted,
            ..Self::default()
        }
    }

    /// The type bindings alone.
    #[must_use]
    pub fn types_only(&self) -> Self {
        Self {
            types: self.types.clone(),
            ..Self::default()
        }
    }

    /// The type and sequence bindings alone: what a materialized view keeps of its names beside
    /// the relations it records another way and the functions its calls record.
    #[must_use]
    pub fn types_and_sequences(&self) -> Self {
        Self {
            types: self.types.clone(),
            sequences: self.sequences.clone(),
            ..Self::default()
        }
    }

    /// The function, type and sequence bindings, with the sequences noted by identity: what a
    /// materialized view being made keeps of its names.
    #[must_use]
    pub fn without_relations(&self) -> Self {
        Self {
            relations: Vec::new(),
            ..self.clone()
        }
    }

    /// These bindings with the type and sequence bindings of `other` added where these hold none
    /// of the name, and the sequences `other` notes by identity.
    #[must_use]
    pub fn with_types_of(mut self, other: &Self) -> Self {
        for (name, schema) in &other.types {
            self.bind_type(name, schema);
        }
        for (name, schema) in &other.sequences {
            self.bind_sequence(name, schema);
        }
        for identity in &other.identities {
            self.note_identity(&identity.schema, &identity.name, identity.mark);
        }
        self.noted |= other.noted;
        self
    }

    /// The bindings without those to a temporary schema: a routine or a trigger never keeps one,
    /// since a temporary schema's name is reused by other sessions, after a restart too. A name
    /// whose binding is dropped is looked up in the kept path when the body runs.
    #[must_use]
    pub fn without_temporary(&self) -> Self {
        let keep = |entries: &[(String, String)]| -> Vec<(String, String)> {
            entries
                .iter()
                .filter(|(_, schema)| !schema.starts_with(crate::TEMP_SCHEMA_PREFIX))
                .cloned()
                .collect()
        };
        Self {
            relations: keep(&self.relations),
            sequences: keep(&self.sequences),
            functions: keep(&self.functions),
            types: keep(&self.types),
            identities: self
                .identities
                .iter()
                .filter(|i| !i.schema.starts_with(crate::TEMP_SCHEMA_PREFIX))
                .cloned()
                .collect(),
            noted: self.noted,
        }
    }

    /// The bindings without those to `schema`.
    #[must_use]
    pub fn without_schema(&self, schema: &str) -> Self {
        let keep = |entries: &[(String, String)]| -> Vec<(String, String)> {
            entries
                .iter()
                .filter(|(_, s)| s != schema)
                .cloned()
                .collect()
        };
        Self {
            relations: keep(&self.relations),
            sequences: keep(&self.sequences),
            functions: keep(&self.functions),
            types: keep(&self.types),
            identities: self
                .identities
                .iter()
                .filter(|i| i.schema != schema)
                .cloned()
                .collect(),
            noted: self.noted,
        }
    }

    /// These bindings, with each name `other` binds that they do not added.
    #[must_use]
    pub fn merged(mut self, other: &Self) -> Self {
        for (name, schema) in &other.relations {
            self.bind_relation(name, schema);
        }
        for (name, schema) in &other.sequences {
            self.bind_sequence(name, schema);
        }
        for (name, schema) in &other.functions {
            self.bind_function(name, schema);
        }
        for (name, schema) in &other.types {
            self.bind_type_in_body(name, schema);
        }
        for identity in &other.identities {
            self.note_identity(&identity.schema, &identity.name, identity.mark);
        }
        self.noted |= other.noted;
        self
    }

    /// Every schema a name is bound to, each as often as it is bound.
    pub fn schemas(&self) -> impl Iterator<Item = &String> {
        self.relations
            .iter()
            .chain(&self.sequences)
            .chain(&self.functions)
            .chain(&self.types)
            .map(|(_, schema)| schema)
    }

    /// The bindings with each name bound to one of `shut` bound instead to a schema no object is
    /// in: the name of the schema after a NUL, which [`distrusted_schema`] reads back.
    #[must_use]
    pub fn shut_off(&self, shut: &[String]) -> Self {
        let redirect = |entries: &[(String, String)]| -> Vec<(String, String)> {
            entries
                .iter()
                .map(|(name, schema)| {
                    if shut.contains(schema) {
                        (name.clone(), format!("{DISTRUSTED_PREFIX}{schema}"))
                    } else {
                        (name.clone(), schema.clone())
                    }
                })
                .collect()
        };
        Self {
            relations: redirect(&self.relations),
            sequences: redirect(&self.sequences),
            functions: redirect(&self.functions),
            types: redirect(&self.types),
            identities: self.identities.clone(),
            noted: self.noted,
        }
    }

    /// Bind the relation `name` to `schema`, unless it is bound already (the first resolution of a
    /// name is the one a definition reads).
    pub(crate) fn bind_relation(&mut self, name: &str, schema: &str) {
        if self.relation_schema(name).is_none() {
            self.relations.push((name.to_owned(), schema.to_owned()));
        }
    }

    /// Bind the sequence `name` to `schema`, unless it is bound already.
    pub(crate) fn bind_sequence(&mut self, name: &str, schema: &str) {
        if self.sequence_schema(name).is_none() {
            self.sequences.push((name.to_owned(), schema.to_owned()));
        }
    }

    /// Bind the function `name` to `schema`, unless it is bound already.
    pub(crate) fn bind_function(&mut self, name: &str, schema: &str) {
        if self.function_schema(name).is_none() {
            self.functions.push((name.to_owned(), schema.to_owned()));
        }
    }

    /// Bind the user-defined type `name` to `schema`, unless it is bound already. A type of the
    /// default schema needs no entry.
    pub(crate) fn bind_type(&mut self, name: &str, schema: &str) {
        if schema != nusadb_core::PUBLIC_SCHEMA && self.type_schema(name).is_none() {
            self.types.push((name.to_owned(), schema.to_owned()));
        }
    }

    /// Bind the user-defined type `name` to `schema` in the record of a routine body or a trigger's
    /// action, unless it is bound already. Unlike [`bind_type`](Self::bind_type), a type of the
    /// default schema is recorded too: such a record reads a name it does not hold through its kept
    /// path, where a type of the name made later in a schema ahead of the default one would answer.
    pub(crate) fn bind_type_in_body(&mut self, name: &str, schema: &str) {
        if self.type_schema(name).is_none() {
            self.types.push((name.to_owned(), schema.to_owned()));
        }
    }

    /// Whether the record binds a type name to a schema other than the default one, which a release
    /// that files every type in the default schema would misread.
    #[must_use]
    pub fn binds_types_outside_default(&self) -> bool {
        self.types
            .iter()
            .any(|(_, schema)| schema != nusadb_core::PUBLIC_SCHEMA)
    }

    /// The bindings as text: each `r` (relation), `s` (sequence), `f` (function) or `t` (type)
    /// entry followed by its name and schema, each written as its byte length, a colon, and the
    /// bytes.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for (kind, entries) in [
            ('r', &self.relations),
            ('s', &self.sequences),
            ('f', &self.functions),
            ('t', &self.types),
        ] {
            for (name, schema) in entries {
                out.push(kind);
                for part in [name, schema] {
                    out.push_str(&part.len().to_string());
                    out.push(':');
                    out.push_str(part);
                }
            }
        }
        out
    }

    /// The bindings [`encode`](Self::encode) wrote, or `None` for text it did not write.
    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        fn part(rest: &mut &str) -> Option<String> {
            let (len, tail) = rest.split_once(':')?;
            let len: usize = len.parse().ok()?;
            let value = tail.get(..len)?;
            *rest = tail.get(len..)?;
            Some(value.to_owned())
        }
        let mut bindings = Self::default();
        let mut rest = text;
        while let Some(kind) = rest.chars().next() {
            rest = rest.get(kind.len_utf8()..)?;
            let (name, schema) = (part(&mut rest)?, part(&mut rest)?);
            match kind {
                'r' => bindings.relations.push((name, schema)),
                's' => bindings.sequences.push((name, schema)),
                'f' => bindings.functions.push((name, schema)),
                't' => bindings.types.push((name, schema)),
                _ => return None,
            }
        }
        Some(bindings)
    }
}

/// What the names of a routine body resolve through: the [`NameBindings`] its names were bound to
/// when it was made and the schemas of the search path in force then (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineNames {
    /// What the body's unqualified names were bound to; empty for a body whose analysis reached
    /// none, or one an earlier release made.
    pub bindings: NameBindings,
    /// The schemas a name the bindings do not hold is looked up in, in order.
    pub path: Vec<String>,
    /// The role that owned each schema the record names when it was made: the schemas of the path
    /// and of the bindings, and those the body names qualified. A schema dropped since and made
    /// again by another role is not the one the routine was made over (see
    /// [`RoutineNames::distrust`]). A schema the body names that did not exist then is noted with
    /// [`ABSENT_OWNER`]. Empty for a record kept before owners were.
    pub owners: Vec<(String, String)>,
    /// Why every call of the routine is refused, when it is (see [`Frozen`]).
    pub frozen: Option<Frozen>,
    /// The schemas the analysis of the body found it naming qualified, for the owners to be noted
    /// as the record is kept. Never written.
    pub qualified: Vec<String>,
    /// The schemas the record names that are not the ones it was made over: nothing in them
    /// answers the body, by a binding, through the path or by a qualified name. Never written;
    /// found as the routine is read (see [`RoutineNames::distrust`]).
    pub distrusted: Vec<String>,
    /// The objects the body reached when the record was kept that its bindings do not hold (one it
    /// names qualified, a procedure it calls), as `(kind, schema, name)`. Each is read as it is,
    /// whoever owns it. Any other object a call reaches, through the path or by a qualified name,
    /// is read only when the routine's owner can vouch for it, checked at each call
    /// (`crate::executor` keeps no record of it).
    pub reached: Vec<(ReadKind, String, String)>,
    /// The objects an unqualified name of the body resolved to when this release first opened the
    /// database an earlier release made it in, that neither its owner nor a superuser owns, in a
    /// schema its owner does not own (`table public.cfg`). They stay bound, as the body read them
    /// before, and are listed for review in `information_schema.nusadb_routine_foreign_reads`.
    pub foreign: Vec<String>,
    /// The routine or trigger the record is of, whose owner (its table's owner, for a trigger) an
    /// object a call reaches is checked against. Never written; set as the routine is read.
    pub of: Option<RoutineOf>,
    /// What the analysis of the body found it naming when it was made. Never written.
    pub reads: BodyReads,
}

/// The routine or trigger a [`RoutineNames`] is of, or the view or row-level security policy that
/// answers for a sequence its text names by a value it computes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutineOf {
    /// The function `name` of `schema`.
    Function {
        /// Its schema.
        schema: String,
        /// Its name.
        name: String,
    },
    /// The procedure `name` of `schema`.
    Procedure {
        /// Its schema.
        schema: String,
        /// Its name.
        name: String,
    },
    /// The trigger `name` of the table `table` of `schema`.
    Trigger {
        /// The schema of its table.
        schema: String,
        /// Its table.
        table: String,
        /// Its name.
        name: String,
    },
    /// The materialized view `name` of `schema`.
    MaterializedView {
        /// Its schema.
        schema: String,
        /// Its name.
        name: String,
    },
    /// The view `name` of `schema`.
    View {
        /// Its schema.
        schema: String,
        /// Its name.
        name: String,
    },
    /// The row-level security policy `name` of the table `table` of `schema`.
    Policy {
        /// The schema of its table.
        schema: String,
        /// Its table.
        table: String,
        /// Its name.
        name: String,
    },
}

impl RoutineOf {
    /// It as a message names it (`function app.f()`, `trigger t on app.items`).
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Function { schema, name } => {
                format!("function {}()", super::qualified_display(schema, name))
            },
            Self::Procedure { schema, name } => {
                format!("procedure {}()", super::qualified_display(schema, name))
            },
            Self::Trigger {
                schema,
                table,
                name,
            } => format!(
                "trigger {name} on {}",
                super::qualified_display(schema, table)
            ),
            Self::View { schema, name } => {
                format!("view {}", super::qualified_display(schema, name))
            },
            Self::MaterializedView { schema, name } => {
                format!(
                    "materialized view {}",
                    super::qualified_display(schema, name)
                )
            },
            Self::Policy {
                schema,
                table,
                name,
            } => format!(
                "policy {name} on {}",
                super::qualified_display(schema, table)
            ),
        }
    }

    /// The object whose owner an object a call reaches is checked against: the routine or the
    /// view, or the table of a trigger or a policy.
    #[must_use]
    pub fn owner_object(&self) -> (ObjectKind, &str, &str) {
        match self {
            Self::Function { schema, name } => (ObjectKind::Function, schema, name),
            Self::Procedure { schema, name } => (ObjectKind::Procedure, schema, name),
            Self::Trigger { schema, table, .. } | Self::Policy { schema, table, .. } => {
                (ObjectKind::Table, schema, table)
            },
            Self::View { schema, name } | Self::MaterializedView { schema, name } => {
                (ObjectKind::Table, schema, name)
            },
        }
    }

    /// Whether the owner it answers to is that of a table, not its own: a trigger's or a policy's.
    #[must_use]
    pub const fn answers_for_its_table(&self) -> bool {
        matches!(self, Self::Trigger { .. } | Self::Policy { .. })
    }
}

/// Why every call of a routine, or every firing of a trigger's action, is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frozen {
    /// Its text cannot be read as SQL tokens, so what it reads is not known.
    Unreadable,
    /// An earlier release made it and it has no record yet: the database has not been opened by
    /// this release as a primary since. Never written.
    Unchecked,
}

impl Default for RoutineNames {
    /// No bindings, and the default schema alone.
    fn default() -> Self {
        Self {
            bindings: NameBindings::default(),
            path: vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
            owners: Vec::new(),
            frozen: None,
            qualified: Vec::new(),
            distrusted: Vec::new(),
            reached: Vec::new(),
            foreign: Vec::new(),
            of: None,
            reads: BodyReads::default(),
        }
    }
}

/// The mark a routine record of the first form starts with: the path and the bindings.
const ROUTINE_RECORD: char = '1';

/// The mark a routine record that keeps the owners of its schemas started with before it noted
/// the schemas its text names that did not exist; read as a record to be completed.
const ROUTINE_RECORD_WITH_OWNERS: char = '2';

/// The mark a complete routine record starts with: the path, the owners of every schema it names,
/// why its calls are refused if they are, the objects it reached, those of other roles it was
/// bound to as an earlier release left it, and the bindings.
const ROUTINE_RECORD_COMPLETE: char = '3';

/// The mark of a complete routine record that also keeps the sequences its text names by a name
/// known when it was made, with their identities ([`NameBindings::identities`]), before the
/// bindings: what a trigger's `WHEN` condition keeps.
const ROUTINE_RECORD_WITH_IDENTITIES: char = '4';

/// The owner a record notes for a schema that did not exist when it was kept.
///
/// It is a NUL, which no role's name holds. Such a schema counts only while the routine's owner or
/// a superuser owns it.
pub const ABSENT_OWNER: &str = "\u{0}";

/// The schema a name bound to a distrusted schema is looked up in instead: the name of the schema
/// after a NUL, which no schema's name starts with, so nothing is found there.
const DISTRUSTED_PREFIX: char = '\u{0}';

/// Each text of `parts`, written as its byte length, a colon, and the bytes.
fn push_parts<'p>(out: &mut String, parts: impl IntoIterator<Item = &'p String>) {
    for part in parts {
        out.push_str(&part.len().to_string());
        out.push(':');
        out.push_str(part);
    }
}

/// The texts [`push_parts`] wrote at the start of `rest`, up to a NUL, and what follows the NUL.
fn read_parts(mut rest: &str) -> Option<(Vec<String>, &str)> {
    let mut parts = Vec::new();
    loop {
        if let Some(after) = rest.strip_prefix('\u{0}') {
            return Some((parts, after));
        }
        let (len, tail) = rest.split_once(':')?;
        let len: usize = len.parse().ok()?;
        parts.push(tail.get(..len)?.to_owned());
        rest = tail.get(len..)?;
    }
}

impl RoutineNames {
    /// The record as text: the mark `3`, each schema of the path written as its byte length, a
    /// colon, and the bytes, then a NUL, each schema and its owner written the same way, a NUL,
    /// what its calls are refused for ([`Frozen::Unreadable`]: one empty text) written the same
    /// way, a NUL, each object it reached (its kind's letter, its schema, a NUL and its name) the
    /// same way, a NUL, each object of [`Self::foreign`] the same way, a NUL, and the
    /// [`NameBindings::encode`] text.
    /// A record whose bindings note sequences by identity ([`NameBindings::identities`]) is marked
    /// `4` instead, and keeps them ([`encode_identities`]) before the bindings.
    #[must_use]
    pub fn encode(&self) -> String {
        let with_identities = !self.bindings.identities.is_empty();
        let mut out = String::from(if with_identities {
            ROUTINE_RECORD_WITH_IDENTITIES
        } else {
            ROUTINE_RECORD_COMPLETE
        });
        push_parts(&mut out, &self.path);
        out.push('\u{0}');
        push_parts(
            &mut out,
            self.owners
                .iter()
                .flat_map(|(schema, owner)| [schema, owner]),
        );
        out.push('\u{0}');
        let unreadable = [String::new()];
        if matches!(self.frozen, Some(Frozen::Unreadable)) {
            push_parts(&mut out, &unreadable);
        }
        out.push('\u{0}');
        let reached: Vec<String> = self
            .reached
            .iter()
            .map(|(kind, schema, name)| format!("{}{schema}\u{0}{name}", kind.letter()))
            .collect();
        push_parts(&mut out, &reached);
        out.push('\u{0}');
        push_parts(&mut out, &self.foreign);
        out.push('\u{0}');
        if with_identities {
            out.push_str(&encode_identities(&self.bindings.identities));
        }
        out.push_str(&self.bindings.encode());
        out
    }

    /// The record [`encode`](Self::encode) wrote, or one of an earlier form, or `None` for text of
    /// none.
    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        if let Some(rest) = text.strip_prefix(ROUTINE_RECORD) {
            let (path, bindings) = read_parts(rest)?;
            return Some(Self {
                bindings: NameBindings::decode(bindings)?,
                path,
                ..Self::default()
            });
        }
        let with_identities = text.starts_with(ROUTINE_RECORD_WITH_IDENTITIES);
        let (complete, rest) = if let Some(rest) = text
            .strip_prefix(ROUTINE_RECORD_COMPLETE)
            .or_else(|| text.strip_prefix(ROUTINE_RECORD_WITH_IDENTITIES))
        {
            (true, rest)
        } else {
            (false, text.strip_prefix(ROUTINE_RECORD_WITH_OWNERS)?)
        };
        let (path, rest) = read_parts(rest)?;
        let (owners, rest) = read_parts(rest)?;
        if owners.len() % 2 != 0 {
            return None;
        }
        let owners = owners
            .chunks(2)
            .filter_map(|pair| match pair {
                [schema, owner] => Some((schema.clone(), owner.clone())),
                _ => None,
            })
            .collect();
        let (frozen, reached, foreign, bindings) = if complete {
            let (frozen, rest) = read_parts(rest)?;
            let frozen = match frozen.as_slice() {
                [] => None,
                [only] if only.is_empty() => Some(Frozen::Unreadable),
                _ => return None,
            };
            let (reached, rest) = read_parts(rest)?;
            let reached = reached
                .iter()
                .map(|part| {
                    let mut chars = part.chars();
                    let kind = ReadKind::from_letter(chars.next()?)?;
                    let (schema, name) = chars.as_str().split_once('\u{0}')?;
                    Some((kind, schema.to_owned(), name.to_owned()))
                })
                .collect::<Option<Vec<_>>>()?;
            let (foreign, bindings) = read_parts(rest)?;
            (frozen, reached, foreign, bindings)
        } else {
            (None, Vec::new(), Vec::new(), rest)
        };
        let (identities, bindings) = if with_identities {
            let (identities, bindings) = decode_identities(bindings)?;
            (Some(identities), bindings)
        } else {
            (None, bindings)
        };
        let bindings = NameBindings::decode(bindings)?;
        Some(Self {
            bindings: match identities {
                Some(identities) => bindings.with_identities(identities),
                None => bindings,
            },
            path,
            owners,
            frozen,
            reached,
            foreign,
            ..Self::default()
        })
    }

    /// Whether `text` is a record of the complete form, which the database's first open by this
    /// release does not need to complete.
    #[must_use]
    pub fn is_complete(text: &str) -> bool {
        Self::decode_kept(text).1
    }

    /// The record `text` holds, as [`RoutineNames::decode`] reads it, and whether it is of the
    /// complete form ([`RoutineNames::is_complete`]), decoding it once.
    #[must_use]
    pub fn decode_kept(text: &str) -> (Option<Self>, bool) {
        let names = Self::decode(text);
        let complete = names.is_some()
            && (text.starts_with(ROUTINE_RECORD_COMPLETE)
                || text.starts_with(ROUTINE_RECORD_WITH_IDENTITIES));
        (names, complete)
    }

    /// The error every call of the routine or firing of the trigger `label` (`function f()`)
    /// fails with while it is [`Frozen`]; `None` when it is not.
    #[must_use]
    pub fn frozen_error(&self, label: &str) -> Option<Error> {
        self.frozen_message(label)
            .map(|(message, sqlstate)| Error::Coded { message, sqlstate })
    }

    /// The message and SQLSTATE of [`Self::frozen_error`].
    #[must_use]
    pub fn frozen_message(&self, label: &str) -> Option<(String, &'static str)> {
        Some(match self.frozen.as_ref()? {
            Frozen::Unreadable => (
                format!(
                    "the text of {label} cannot be read as SQL, so what it reads is not known; \
                     replace {label} to use it"
                ),
                "42601",
            ),
            Frozen::Unchecked => (
                format!(
                    "{label} was made by an earlier release and has not been checked yet: that is \
                     done when the server opens the database as a primary; replace {label} to use \
                     it"
                ),
                "55000",
            ),
        })
    }

    /// The owner the record noted for `schema` when it was made, if it noted one.
    #[must_use]
    pub fn noted_owner(&self, schema: &str) -> Option<&str> {
        self.owners
            .iter()
            .find(|(s, _)| s == schema)
            .map(|(_, owner)| owner.as_str())
    }

    /// Every schema the record names: those of the path, of the bindings and of the owners it
    /// noted, each once.
    #[must_use]
    pub fn schemas(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for schema in self
            .path
            .iter()
            .chain(self.bindings.schemas())
            .chain(self.owners.iter().map(|(schema, _)| schema))
        {
            if !out.contains(schema) {
                out.push(schema.clone());
            }
        }
        out
    }

    /// The record with `distrusted` shut off: those schemas leave the path, a name bound to one of
    /// them is looked up where nothing is found, and a qualified name of one of them finds nothing
    /// in the body (see [`Self::distrusted`]).
    #[must_use]
    pub fn distrust(mut self, distrusted: Vec<String>) -> Self {
        if distrusted.is_empty() {
            return self;
        }
        self.path.retain(|schema| !distrusted.contains(schema));
        self.bindings = self.bindings.shut_off(&distrusted);
        self.distrusted = distrusted;
        self
    }
}

/// Run `work` as the analysis of a routine body whose names `names` hold, over `inner`, with the
/// catalog that resolves them (see [`Bound::routine_body`]). `temporary` says which tables of the
/// session's temporary schema a name the record and the path do not hold may be found in.
pub(super) fn in_routine_body_of<R>(
    inner: &dyn Catalog,
    names: &Arc<RoutineNames>,
    temporary: Temporary,
    work: impl FnOnce(&dyn Catalog) -> R,
) -> R {
    let mark = super::new_body_mark();
    LAST_REFUSAL.with(|cell| cell.replace(None));
    let bound = Bound::routine_body(inner, Arc::clone(names), mark, temporary);
    super::reading_routine_body(Some(mark), || work(&bound))
}

/// `error`, from analyzing a statement of the routine or trigger `label` (`function f()`) whose
/// names `names` hold, made to say so when it is the table, function or type a name of the body was
/// bound to when it was made that no longer exists (dropped, or renamed away): such a call fails
/// rather than read another schema's object of the name, and the error names what bound it. Any
/// other error is returned as it is.
pub(super) fn explain_dropped(
    error: Error,
    catalog: &dyn Catalog,
    names: &RoutineNames,
    label: &str,
) -> Error {
    if super::recording_bindings_now() {
        return error;
    }
    if let Some((message, sqlstate)) = LAST_REFUSAL.with(std::cell::RefCell::take) {
        return Error::Coded { message, sqlstate };
    }
    if let Some(shut) = distrusted_named(&error, names) {
        return super::distrusted_refusal(label, shut);
    }
    let (kind, name, schema, sqlstate) = match &error {
        Error::TableNotFound { name } => match names.bindings.relation_schema(name) {
            Some(schema)
                if matches!(catalog.lookup_table_in(schema, name), Ok(None))
                    && matches!(
                        catalog.lookup_view(&super::qualified_display(schema, name)),
                        Ok(None)
                    ) =>
            {
                ("table", name.as_str(), schema, "42P01")
            },
            _ => return error,
        },
        Error::FunctionNotFound { name } => match names.bindings.function_schema(name) {
            Some(schema) if matches!(catalog.lookup_function_in(schema, name), Ok(None)) => {
                ("function", name.as_str(), schema, "42883")
            },
            _ => return error,
        },
        Error::ObjectNotFound(message) => match missing_type_name(message)
            .and_then(|name| Some((name, names.bindings.type_schema(name)?)))
        {
            Some((name, schema))
                if matches!(
                    catalog.type_schema(&super::qualified_display(schema, name)),
                    Ok(None)
                ) =>
            {
                ("type", name, schema, "42704")
            },
            _ => return error,
        },
        _ => return error,
    };
    Error::Coded {
        message: format!(
            "{kind} {} bound by {label} when it was created no longer exists",
            super::qualified_display(schema, name)
        ),
        sqlstate,
    }
}

/// The distrusted schema (see [`RoutineNames::distrusted`]) whose object `error` failed to find:
/// a name the record bound to it, or a qualified name of it.
fn distrusted_named<'n>(error: &Error, names: &'n RoutineNames) -> Option<&'n str> {
    if names.distrusted.is_empty() {
        return None;
    }
    let (bound, name) = match error {
        Error::TableNotFound { name } => (names.bindings.relation_schema(name), name.as_str()),
        Error::FunctionNotFound { name } => (names.bindings.function_schema(name), name.as_str()),
        Error::ObjectNotFound(message) => {
            let name = missing_type_name(message).unwrap_or_default();
            (names.bindings.type_schema(name), name)
        },
        Error::SchemaNotFound { name } => (None, name.as_str()),
        _ => return None,
    };
    if let Some(shut) = bound.and_then(distrusted_schema) {
        return names
            .distrusted
            .iter()
            .find(|s| *s == shut)
            .map(String::as_str);
    }
    let qualifier = super::split_qualified(name).0.unwrap_or(name);
    names
        .distrusted
        .iter()
        .find(|s| *s == qualifier)
        .map(String::as_str)
}

/// The schema a binding [`NameBindings::shut_off`] redirected was bound to, or `None` for any other
/// schema name.
#[must_use]
pub fn distrusted_schema(schema: &str) -> Option<&str> {
    schema.strip_prefix(DISTRUSTED_PREFIX)
}

/// The bare type name a "type ... does not exist" message names, quoted with a backquote or a
/// double quote; `None` for any other message or a qualified name.
fn missing_type_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("type ")?;
    let quote = rest.chars().next().filter(|c| matches!(c, '`' | '"'))?;
    let (name, _) = rest[1..].split_once(quote)?;
    (!name.contains('.')).then_some(name)
}

/// Which tables of the session's temporary schema a routine body reads by a name its record and
/// its path do not hold.
#[derive(Debug, Clone, Default)]
pub enum Temporary {
    /// None: the body of a trigger's action, or a function's while its names are recorded.
    #[default]
    None,
    /// Any (a procedure's body).
    Any,
    /// Those of these names: the temporary tables the running call of a function made.
    Made(Vec<String>),
}

impl Temporary {
    /// Whether the body may read the session's temporary table `name`.
    fn reaches(&self, name: &str) -> bool {
        match self {
            Self::None => false,
            Self::Any => true,
            Self::Made(names) => names.iter().any(|made| made == name),
        }
    }
}

thread_local! {
    /// The refusal of the object the routine body analyzed last on this thread reached and may not
    /// read ([`Bound::admit`]), for [`explain_dropped`] to give when the analysis fails without it.
    static LAST_REFUSAL: std::cell::RefCell<Option<(String, &'static str)>> =
        const { std::cell::RefCell::new(None) };
}

/// The schema a name a routine body may not read is looked up in ([`Bound::admit`]): two NULs,
/// which no schema's name starts with.
const REFUSED_SCHEMA: &str = "\u{0}\u{0}";

/// Whether `schema` is the one a routine body's lookup of a refused object answers
/// ([`REFUSED_SCHEMA`]); a lookup in it gives the refusal.
pub(super) fn refused_schema(schema: &str) -> bool {
    schema == REFUSED_SCHEMA
}

/// An object whose owner a [`Body`] looked up: its kind, schema and name.
type OwnedObject = (ObjectKind, String, String);

/// What a [`Bound`] made for a routine body resolves through.
struct Body {
    /// The mark of the body (see [`super::routine_body`]): the catalog answers for the body's own
    /// names only while it is the one analyzed.
    mark: u64,
    /// The record: the bindings and the schemas a name the bindings do not hold is looked up in.
    names: Arc<RoutineNames>,
    /// Which tables of the session's temporary schema are looked in after the path.
    temporary: Temporary,
    /// The objects this analysis admitted ([`Bound::admit`]).
    admitted: std::cell::RefCell<Vec<(ReadKind, String, String)>>,
    /// The owners this analysis looked up, by kind, schema and name.
    owners: std::cell::RefCell<Vec<(OwnedObject, String)>>,
    /// The refusal of the last object this analysis may not read.
    refused: std::cell::RefCell<Option<(String, &'static str)>>,
}

impl Body {
    /// The schemas a name the bindings do not hold is looked up in: the kept path, or the default
    /// schema for a record that keeps none.
    fn path(&self) -> &[String] {
        static DEFAULT: std::sync::LazyLock<Vec<String>> =
            std::sync::LazyLock::new(|| vec![nusadb_core::PUBLIC_SCHEMA.to_owned()]);
        if self.names.path.is_empty() {
            &DEFAULT
        } else {
            &self.names.path
        }
    }
}

/// The catalog a stored definition is analyzed under (see the module docs).
pub(super) struct Bound<'a> {
    inner: &'a dyn Catalog,
    names: NameBindings,
    /// Whether a relation or sequence name the record does not hold means the default schema's
    /// object of that name (a definition made without a record whose names must still not follow
    /// the reader's path); otherwise it resolves as the reader resolves it.
    in_default_schema: bool,
    /// Set for the catalog of a routine body ([`Self::routine_body`]).
    body: Option<Body>,
}

impl<'a> Bound<'a> {
    /// The catalog for a definition whose names were bound as `names` record.
    pub(super) const fn new(inner: &'a dyn Catalog, names: NameBindings) -> Self {
        Self {
            inner,
            names,
            in_default_schema: false,
            body: None,
        }
    }

    /// The catalog for a definition made without a record: every unqualified name means the
    /// default schema's object of that name.
    pub(super) fn in_default_schema(inner: &'a dyn Catalog) -> Self {
        Self {
            inner,
            names: NameBindings::default(),
            in_default_schema: true,
            body: None,
        }
    }

    /// The catalog for the body of a routine whose names `names` hold, analyzed with the mark
    /// `mark` (see the module docs). While another text is analyzed (an argument of a call, which
    /// keeps the caller's names, or a stored definition the body reads, which keeps its own), it
    /// answers as `inner` does.
    fn routine_body(
        inner: &'a dyn Catalog,
        names: Arc<RoutineNames>,
        mark: u64,
        temporary: Temporary,
    ) -> Self {
        Self {
            inner,
            names: NameBindings::default(),
            in_default_schema: false,
            body: Some(Body {
                mark,
                names,
                temporary,
                admitted: std::cell::RefCell::default(),
                owners: std::cell::RefCell::default(),
                refused: std::cell::RefCell::default(),
            }),
        }
    }

    /// The body this catalog resolves the names of, while they are the ones analyzed.
    fn answering_body(&self) -> Option<&Body> {
        self.body
            .as_ref()
            .filter(|body| super::routine_body() == Some(body.mark))
    }

    /// Whether `schema` is one the body being analyzed now may not read: a schema its record names
    /// that was dropped and made again by another role since (see [`RoutineNames::distrusted`]).
    /// A name starting with a NUL, where a record redirects a name bound to such a schema, is never
    /// read, by any definition: no schema is made under such a name.
    fn shut(&self, schema: &str) -> bool {
        distrusted_schema(schema).is_some()
            || self
                .answering_body()
                .is_some_and(|body| body.names.distrusted.iter().any(|s| s == schema))
    }

    /// Note that the body whose names are recorded names the object `name` of `kind` with its
    /// schema `schema` ([`super::BodyReads`]).
    fn note_object(&self, kind: super::ReadKind, schema: &str, name: &str) {
        if self.answering_body().is_some() {
            super::note_body_object(kind, schema, name);
        }
    }

    /// [`Self::note_object`] for the qualified name `name`; nothing for an unqualified one.
    fn note_qualified(&self, kind: super::ReadKind, name: &str) {
        if let (Some(schema), bare) = super::split_qualified(name) {
            self.note_object(kind, schema, bare);
        }
    }

    /// [`Self::shut`] for the schema of the qualified name `name`.
    fn shut_qualified(&self, name: &str) -> bool {
        super::split_qualified(name)
            .0
            .is_some_and(|schema| self.shut(schema))
    }

    /// The session's temporary schema, when the body looks in it after its path for `name`: a
    /// procedure's for any name, a function's for a table its running call made, or for any name
    /// when the session calling it runs as the function's owner or as a superuser.
    fn temporary_after(&self, body: &Body, name: &str) -> Option<String> {
        let reaches = body.temporary.reaches(name)
            || (matches!(body.temporary, Temporary::Made(_)) && self.called_by_owner(body));
        if reaches {
            self.inner.temp_schema()
        } else {
            None
        }
    }

    /// Whether the session running the body runs as the routine's owner or as a superuser.
    fn called_by_owner(&self, body: &Body) -> bool {
        let Some(of) = &body.names.of else {
            return false;
        };
        if self.inner.is_superuser() {
            return true;
        }
        let (kind, schema, name) = of.owner_object();
        self.owner(body, kind, schema, name)
            .is_ok_and(|owner| owner == self.inner.current_user())
    }

    /// The owner of the object `name` of `schema` of `kind`, looked up once per analysis.
    fn owner(
        &self,
        body: &Body,
        kind: ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, Error> {
        if let Some((_, owner)) = body
            .owners
            .borrow()
            .iter()
            .find(|((k, s, n), _)| *k == kind && s == schema && n == name)
        {
            return Ok(owner.clone());
        }
        let owner = self.inner.object_owner(kind, schema, name)?;
        body.owners
            .borrow_mut()
            .push(((kind, schema.to_owned(), name.to_owned()), owner.clone()));
        Ok(owner)
    }

    /// Note that the body reached the object `name` of `schema` of `kind`, which exists: while its
    /// names are recorded, as one it reached ([`RoutineNames::reached`]); as it runs, admitted
    /// ([`Self::admit`]).
    fn reach(&self, kind: ReadKind, schema: &str, name: &str) -> Result<(), Error> {
        let Some(body) = self.answering_body() else {
            return Ok(());
        };
        if super::recording_body_now() {
            super::note_body_found(kind, schema, name);
            return Ok(());
        }
        self.admit(body, kind, schema, name)
    }

    /// Whether a call of the body may read the object `name` of `schema` of `kind` that it reached.
    /// It may when the record binds the name to that schema, or names the object as one it
    /// reached ([`RoutineNames::reached`]); when the object is in the session's temporary schema,
    /// which only a name the path does not hold reaches and which is never recorded; and when the
    /// routine's owner (its table's owner, for a trigger) or a superuser owns it. Who owns the schema
    /// it is in does not count: a schema's owner may have let another role create there, or been
    /// given the schema with that role's objects in it. An object admitted so is read by this
    /// analysis only; the next call checks it again. Any other object is refused with
    /// `42501`, naming the routine and the object: whoever may create in a schema of the path, or
    /// in a schema the body names, would otherwise decide what the body reads for every caller.
    fn admit(&self, body: &Body, kind: ReadKind, schema: &str, name: &str) -> Result<(), Error> {
        let Some(of) = &body.names.of else {
            return Ok(());
        };
        if schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
            return Ok(());
        }
        let bound = match kind {
            ReadKind::Relation => body.names.bindings.relation_schema(name),
            ReadKind::Sequence => body.names.bindings.sequence_schema(name),
            ReadKind::Function => body.names.bindings.function_schema(name),
            ReadKind::Type => body.names.bindings.type_schema(name),
            ReadKind::Procedure => None,
        };
        let same = |(k, s, n): &(ReadKind, String, String)| *k == kind && s == schema && n == name;
        if bound == Some(schema)
            || body.names.reached.iter().any(same)
            || body.admitted.borrow().iter().any(same)
        {
            return Ok(());
        }
        let (owner_kind, owner_schema, owner_name) = of.owner_object();
        let routine_owner = self.owner(body, owner_kind, owner_schema, owner_name)?;
        let object_owner = self.owner(body, kind.object_kind(), schema, name)?;
        // A sequence the session's own role owns gains it nothing it could not do itself.
        let admitted = object_owner == routine_owner
            || (kind == ReadKind::Sequence && object_owner == self.inner.current_user())
            || self.inner.role_is_superuser(&object_owner)?;
        if !admitted {
            let refusal = (
                super::late_refusal(of, kind, schema, name, &object_owner),
                "42501",
            );
            body.refused.replace(Some(refusal.clone()));
            LAST_REFUSAL.with(|cell| cell.replace(Some(refusal.clone())));
            return Err(Error::Coded {
                message: refusal.0,
                sqlstate: refusal.1,
            });
        }
        body.admitted
            .borrow_mut()
            .push((kind, schema.to_owned(), name.to_owned()));
        Ok(())
    }

    /// The schema a name of the body resolved to through its path at `schema` means: `schema`
    /// when the call may read the object ([`Self::admit`]), else one where nothing is found and
    /// whose lookup gives the refusal.
    fn admitted_at(&self, body: &Body, kind: ReadKind, schema: String, name: &str) -> String {
        if super::recording_body_now() {
            return schema;
        }
        match self.admit(body, kind, &schema, name) {
            Ok(()) => schema,
            Err(_) => REFUSED_SCHEMA.to_owned(),
        }
    }

    /// The refusal a lookup in [`REFUSED_SCHEMA`] gives.
    fn refusal(&self) -> Error {
        let refused = self
            .body
            .as_ref()
            .and_then(|body| body.refused.borrow().clone());
        refused.map_or_else(
            || Error::Coded {
                message: "the object is not one the routine may read".to_owned(),
                sqlstate: "42501",
            },
            |(message, sqlstate)| Error::Coded { message, sqlstate },
        )
    }

    /// The schema the unqualified relation `name` of a routine body means: the one the record
    /// binds it to, else the first schema of the kept path holding a table or view of the name,
    /// else (for a procedure) the session's temporary schema when it holds a table of the name.
    /// A name found nowhere means the first schema of the path, where it is then not found, so
    /// nothing outside the record and the path answers it; while the body's names are being
    /// recorded, it means nothing, so no binding is recorded for it.
    fn body_relation(&self, body: &Body, name: &str) -> Option<String> {
        if let Some(schema) = body.names.bindings.relation_schema(name) {
            return Some(schema.to_owned());
        }
        let holds = |schema: &str| -> bool {
            if !matches!(self.inner.lookup_table_in(schema, name), Ok(None)) {
                return true;
            }
            let key = super::qualified_display(schema, name);
            matches!(self.inner.lookup_view(&key), Ok(Some(_)))
                && super::select::view_filed_here(self.inner, &key, schema).unwrap_or(true)
        };
        if let Some(schema) = body.path().iter().find(|schema| holds(schema)) {
            return Some(self.admitted_at(body, ReadKind::Relation, schema.clone(), name));
        }
        if let Some(temp) = self.temporary_after(body, name)
            && !matches!(self.inner.lookup_table_in(&temp, name), Ok(None))
        {
            return Some(temp);
        }
        if super::recording_bindings_now() {
            super::note_body_unresolved(super::ReadKind::Relation, name);
            return None;
        }
        body.path().first().cloned()
    }

    /// [`Self::body_relation`] for the sequence a `nextval` / `currval` / `setval` literal names.
    fn body_sequence(&self, body: &Body, name: &str) -> Option<String> {
        if let Some(schema) = body.names.bindings.sequence_schema(name) {
            return Some(schema.to_owned());
        }
        let holds = |schema: &str| !matches!(self.inner.sequence_in(schema, name), Ok(false));
        if let Some(schema) = body.path().iter().find(|schema| holds(schema)) {
            return Some(self.admitted_at(body, ReadKind::Sequence, schema.clone(), name));
        }
        if let Some(temp) = self.temporary_after(body, name)
            && holds(&temp)
        {
            return Some(temp);
        }
        if super::recording_bindings_now() {
            super::note_body_unresolved(super::ReadKind::Sequence, name);
            return None;
        }
        body.path().first().cloned()
    }

    /// The schema the unqualified user-defined type `name` of a routine body means: the one the
    /// record binds it to, else the first schema of the kept path holding a type of the name
    /// (recorded, the default schema's included, while the body's names are recorded). A name
    /// found nowhere means the first schema of the path, where it is then not found; while the
    /// names are recorded it means nothing. The caller's path never answers, and neither does a
    /// temporary schema, which holds no type.
    fn body_type(&self, body: &Body, name: &str) -> Option<String> {
        if let Some(schema) = body.names.bindings.type_schema(name) {
            return Some(schema.to_owned());
        }
        let holds = |schema: &str| {
            let key = super::qualified_display(schema, name);
            matches!(self.inner.type_schema(&key), Ok(Some(found)) if found == schema)
        };
        if let Some(schema) = Self::routine_schemas(body).find(|schema| holds(schema)) {
            super::note_binding(|names| names.bind_type_in_body(name, schema));
            return Some(self.admitted_at(body, ReadKind::Type, schema.clone(), name));
        }
        if super::recording_bindings_now() {
            return None;
        }
        body.path().first().cloned()
    }

    /// The schemas of the kept path a routine body looks a function or a procedure up in: never
    /// a temporary one, which holds no routine.
    fn routine_schemas(body: &Body) -> impl Iterator<Item = &String> {
        body.path()
            .iter()
            .filter(|schema| !schema.starts_with(crate::TEMP_SCHEMA_PREFIX))
    }

    fn relation(&self, name: &str) -> Option<&str> {
        if super::in_routine_body() {
            return None;
        }
        self.names
            .relation_schema(name)
            .or_else(|| self.in_default_schema.then_some(nusadb_core::PUBLIC_SCHEMA))
    }

    fn sequence(&self, name: &str) -> Option<&str> {
        if super::in_routine_body() {
            return None;
        }
        self.names
            .sequence_schema(name)
            .or_else(|| self.in_default_schema.then_some(nusadb_core::PUBLIC_SCHEMA))
    }

    /// A type name the record does not hold means the default schema's type: a definition made
    /// since types had schemas records every type outside it it names, and before that every type
    /// was in the default schema. It never follows the reader's search path. The body of a function
    /// the definition calls binds nothing.
    fn type_<'n>(&'n self, name: &str) -> Option<&'n str> {
        if super::in_routine_body() {
            return None;
        }
        Some(
            self.names
                .type_schema(name)
                .unwrap_or(nusadb_core::PUBLIC_SCHEMA),
        )
    }

    /// A function name the record does not hold means the default schema's function: a
    /// definition made since functions had schemas records every function it calls, and before
    /// that every function was in the default schema. It never follows the reader's search path.
    /// The body of a function the definition calls binds nothing: it resolves as the reader does.
    fn function<'n>(&'n self, name: &str) -> Option<&'n str> {
        if super::in_routine_body() {
            return None;
        }
        Some(
            self.names
                .function_schema(name)
                .unwrap_or(nusadb_core::PUBLIC_SCHEMA),
        )
    }
}

impl Catalog for Bound<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        self.inner.catalog_for_stored_sql()
    }
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        if let (Some(schema), bare) = super::split_qualified(name) {
            self.note_qualified(super::ReadKind::Relation, name);
            if self.shut_qualified(name) {
                return Ok(None);
            }
            let found = self.inner.lookup_table(name)?;
            if found.is_some() {
                self.reach(ReadKind::Relation, schema, bare)?;
            }
            return Ok(found);
        }
        if let Some(body) = self.answering_body() {
            return self
                .body_relation(body, name)
                .map_or(Ok(None), |schema| self.lookup_table_in(&schema, name));
        }
        if self.body.is_some() {
            return self.inner.lookup_table(name);
        }
        self.relation(name).map_or_else(
            || self.inner.lookup_table(name),
            |schema| self.inner.lookup_table_in(schema, name),
        )
    }
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        if schema == REFUSED_SCHEMA {
            return Err(self.refusal());
        }
        self.note_object(super::ReadKind::Relation, schema, name);
        if self.shut(schema) {
            return Ok(None);
        }
        let found = self.inner.lookup_table_in(schema, name)?;
        if found.is_some() {
            self.reach(ReadKind::Relation, schema, name)?;
        }
        Ok(found)
    }
    fn bound_relation(&self, name: &str) -> Option<String> {
        if let Some(body) = self.answering_body() {
            return self.body_relation(body, name);
        }
        if self.body.is_some() {
            return self.inner.bound_relation(name);
        }
        self.relation(name).map(str::to_owned)
    }
    fn bound_sequence(&self, name: &str) -> Option<String> {
        if let Some(body) = self.answering_body() {
            return self.body_sequence(body, name);
        }
        if self.body.is_some() {
            return self.inner.bound_sequence(name);
        }
        self.sequence(name).map(str::to_owned)
    }
    fn recorded_sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Option<crate::analyzer::SequenceMark> {
        if let Some(body) = self.answering_body() {
            return body.names.bindings.identity_of(schema, name);
        }
        if self.body.is_some() {
            return self.inner.recorded_sequence_id(schema, name);
        }
        self.names
            .identity_of(schema, name)
            .or_else(|| self.inner.recorded_sequence_id(schema, name))
    }
    // The definition's own record says whether it noted its sequences, not one it is read under.
    fn notes_sequences(&self) -> bool {
        if let Some(body) = self.answering_body() {
            return body.names.bindings.identities_noted();
        }
        if self.body.is_some() {
            return self.inner.notes_sequences();
        }
        self.names.identities_noted()
    }
    // A routine body calls the function its record binds the name to; any other name is looked up
    // in its kept path ([`Catalog::lookup_function`]).
    fn bound_function(&self, name: &str) -> Option<String> {
        if let Some(body) = self.answering_body() {
            return body.names.bindings.function_schema(name).map(str::to_owned);
        }
        if self.body.is_some() {
            return self.inner.bound_function(name);
        }
        self.function(name).map(str::to_owned)
    }
    // A routine body's type names resolve like its relation names ([`Self::body_type`]).
    fn bound_type(&self, name: &str) -> Option<String> {
        if let Some(body) = self.answering_body() {
            return self.body_type(body, name);
        }
        if self.body.is_some() {
            return self.inner.bound_type(name);
        }
        self.type_(name).map(str::to_owned)
    }
    fn lookup_function_in(&self, schema: &str, name: &str) -> Result<Option<FunctionDef>, Error> {
        if schema == REFUSED_SCHEMA {
            return Err(self.refusal());
        }
        self.note_object(super::ReadKind::Function, schema, name);
        if self.shut(schema) {
            return Ok(None);
        }
        let found = self.inner.lookup_function_in(schema, name)?;
        if found.is_some() {
            self.reach(ReadKind::Function, schema, name)?;
        }
        Ok(found)
    }
    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<super::ProcedureDef>, Error> {
        if schema.is_none()
            && let Some(body) = self.answering_body()
        {
            for schema in Self::routine_schemas(body) {
                if let Some(found) = self.inner.lookup_procedure(Some(schema), name)? {
                    self.reach(ReadKind::Procedure, schema, name)?;
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
        if let Some(schema) = schema
            && self.answering_body().is_some()
        {
            super::note_body_schema(schema);
        }
        if schema.is_some_and(|schema| self.shut(schema)) {
            return Ok(None);
        }
        let found = self.inner.lookup_procedure(schema, name)?;
        if let Some(schema) = schema
            && found.is_some()
        {
            self.reach(ReadKind::Procedure, schema, name)?;
        }
        Ok(found)
    }
    // For a definition, a name the record does not hold resolves as the reader resolves it (see
    // `in_default_schema`); for a routine body, through the path it keeps.
    fn search_path(&self) -> Vec<String> {
        if let Some(body) = self.answering_body() {
            let mut path = body.path().to_vec();
            if matches!(body.temporary, Temporary::Any) {
                path.extend(self.inner.temp_schema());
            }
            return path;
        }
        self.inner.search_path()
    }
    fn routine_path(&self) -> Option<Vec<String>> {
        if let Some(body) = self.answering_body() {
            return Some(body.path().to_vec());
        }
        self.inner.routine_path()
    }
    fn current_schema(&self) -> String {
        if let Some(body) = self.answering_body() {
            return body
                .path()
                .first()
                .cloned()
                .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned());
        }
        self.inner.current_schema()
    }
    // While the names of a routine body are recorded, no name resolves to the session's
    // temporary schema: its name is another session's after this one ends (or the server
    // restarts), so a binding to it would read that session's table.
    fn temp_schema(&self) -> Option<String> {
        if self.answering_body().is_some() && super::recording_bindings_now() {
            return None;
        }
        self.inner.temp_schema()
    }
    fn session_timezone(&self) -> Option<String> {
        self.inner.session_timezone()
    }
    fn list_indexes(&self, table: &str) -> Result<Vec<IndexInfo>, Error> {
        self.inner.list_indexes(table)
    }
    fn table_stats(&self, table: &str) -> Result<Option<nusadb_core::TableStats>, Error> {
        self.inner.table_stats(table)
    }
    fn approx_row_count(&self, table: &str) -> Result<u64, Error> {
        self.inner.approx_row_count(table)
    }
    fn list_indexes_in(&self, schema: &str, name: &str) -> Result<Vec<IndexInfo>, Error> {
        self.inner.list_indexes_in(schema, name)
    }
    fn table_stats_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, Error> {
        self.inner.table_stats_in(schema, name)
    }
    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, Error> {
        self.inner.approx_row_count_in(schema, name)
    }
    fn has_instead_of_trigger(&self, name: &str, event: TriggerEvent) -> Result<bool, Error> {
        self.inner.has_instead_of_trigger(name, event)
    }
    fn lookup_view(&self, name: &str) -> Result<Option<String>, Error> {
        self.note_qualified(super::ReadKind::Relation, name);
        if self.shut_qualified(name) {
            return Ok(None);
        }
        let found = self.inner.lookup_view(name)?;
        if found.is_some() {
            let (schema, bare) = super::split_qualified(name);
            self.reach(
                ReadKind::Relation,
                schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                bare,
            )?;
        }
        Ok(found)
    }

    fn view_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.view_filed_in(key)
    }
    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.sequence_filed_in(key)
    }
    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, Error> {
        self.inner.lookup_view_columns(name)
    }
    fn lookup_view_check_option(&self, name: &str) -> Result<bool, Error> {
        self.inner.lookup_view_check_option(name)
    }
    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<NameBindings>, Error> {
        self.inner.lookup_view_bindings(key, definition)
    }
    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, Error> {
        if schema == REFUSED_SCHEMA {
            return Err(self.refusal());
        }
        self.note_object(super::ReadKind::Sequence, schema, name);
        if self.shut(schema) {
            // A sequence is named by text, which the call resolves again as it runs: refuse the
            // schema here rather than leave the text to find another role's sequence there.
            if let Some(of) = self
                .answering_body()
                .and_then(|body| body.names.of.as_ref())
            {
                return Err(super::distrusted_refusal(&of.label(), schema));
            }
            return Ok(false);
        }
        let found = self.inner.sequence_in(schema, name)?;
        if found {
            self.reach(ReadKind::Sequence, schema, name)?;
        }
        Ok(found)
    }
    fn sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::analyzer::SequenceMark>, Error> {
        if schema == REFUSED_SCHEMA || self.shut(schema) {
            return Ok(None);
        }
        self.inner.sequence_id(schema, name)
    }
    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &PolicyDef,
    ) -> Result<Option<NameBindings>, Error> {
        self.inner.lookup_policy_bindings(schema, table, policy)
    }
    fn lookup_function(&self, name: &str) -> Result<Option<FunctionDef>, Error> {
        if let Some(body) = self.answering_body() {
            for schema in Self::routine_schemas(body) {
                if let Some(found) = self.inner.lookup_function_in(schema, name)? {
                    self.reach(ReadKind::Function, schema, name)?;
                    return Ok(Some(found));
                }
            }
            super::note_body_unresolved(super::ReadKind::Function, name);
            return Ok(None);
        }
        self.inner.lookup_function(name)
    }
    fn any_inheritance(&self) -> Result<bool, Error> {
        self.inner.any_inheritance()
    }
    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, Error> {
        self.inner.inheritance_descendants(table)
    }
    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, Error> {
        self.inner.partition_key_columns(table)
    }
    fn inheritance_fingerprint(&self) -> Result<u64, Error> {
        self.inner.inheritance_fingerprint()
    }
    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[PruneConstraint],
    ) -> Result<Vec<String>, Error> {
        self.inner.partitions_to_prune(parent, constraints)
    }
    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
        self.inner.lookup_composite(name)
    }
    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        self.inner.lookup_composite_column(schema, table, column)
    }
    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        self.inner.lookup_enum_column(schema, table, column)
    }
    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        self.inner.enum_labels(name)
    }
    fn domain_base_type(&self, name: &str) -> Result<Option<nusadb_core::ColumnType>, Error> {
        self.inner.domain_base_type(name)
    }
    fn type_schema(&self, key: &str) -> Result<Option<String>, Error> {
        if self.answering_body().is_some()
            && let (Some(schema), _) = super::split_qualified(key)
        {
            super::note_body_schema(schema);
        }
        if self.shut_qualified(key) {
            return Ok(None);
        }
        let found = self.inner.type_schema(key)?;
        // A default-schema type's key is its bare name (`public.mood` is keyed `mood`).
        let (schema, name) = match super::split_qualified(key) {
            (Some(schema), name) => (schema, name),
            (None, name) => (nusadb_core::PUBLIC_SCHEMA, name),
        };
        if found.as_deref() == Some(schema) && self.answering_body().is_some() {
            self.reach(ReadKind::Type, schema, name)?;
        }
        Ok(found)
    }
    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
        if self.shut_qualified(key) {
            return Ok(None);
        }
        self.inner.type_identity(key)
    }
    fn is_superuser(&self) -> bool {
        self.inner.is_superuser()
    }
    fn view_definer(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.view_definer(key)
    }
    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error> {
        self.inner.rls_enabled(schema, name)
    }
    fn current_user(&self) -> String {
        self.inner.current_user()
    }
    fn policy_roles(&self) -> Result<Vec<String>, Error> {
        self.inner.policy_roles()
    }
    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        self.inner.prepared_transactions()
    }
    fn sessions(&self) -> Result<Vec<crate::sessions::SessionRow>, Error> {
        self.inner.sessions()
    }
    fn note_session_signal(&self) {
        self.inner.note_session_signal();
    }
    fn lookup_policies(&self, schema: &str, name: &str) -> Result<Vec<PolicyDef>, Error> {
        self.inner.lookup_policies(schema, name)
    }
    fn has_privilege(
        &self,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        self.inner.has_privilege(kind, object, privilege)
    }
    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        self.inner.has_column_privilege(object, column, privilege)
    }
    fn has_any_column_privilege(&self, object: &str, privilege: Privilege) -> Result<bool, Error> {
        self.inner.has_any_column_privilege(object, privilege)
    }
    fn may_grant_object(
        &self,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        self.inner.may_grant_object(kind, object, privilege)
    }
    fn may_create_role(&self) -> Result<bool, Error> {
        self.inner.may_create_role()
    }
    fn may_create_database(&self) -> Result<bool, Error> {
        self.inner.may_create_database()
    }
    fn may_administer_role(&self, role: &str) -> Result<bool, Error> {
        self.inner.may_administer_role(role)
    }
    fn may_assume_role(&self, role: &str) -> Result<bool, Error> {
        self.inner.may_assume_role(role)
    }
    fn role_exists(&self, name: &str) -> Result<bool, Error> {
        self.inner.role_exists(name)
    }
    fn owns_object(&self, kind: ObjectKind, object: &str) -> Result<bool, Error> {
        self.inner.owns_object(kind, object)
    }
    fn object_owner(&self, kind: ObjectKind, schema: &str, name: &str) -> Result<String, Error> {
        self.inner.object_owner(kind, schema, name)
    }
    fn role_is_superuser(&self, role: &str) -> Result<bool, Error> {
        self.inner.role_is_superuser(role)
    }
}

#[cfg(test)]
mod tests {
    use super::{Frozen, NameBindings, ReadKind, RoutineNames, SequenceMark};

    /// A routine's record keeps its path and bindings through text, whatever the names hold, and
    /// refuses text it did not write.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one record written and read back in each of its forms, checked in turn"
    )]
    fn routine_names_round_trip_through_their_record() {
        let mut bindings = NameBindings::default();
        bindings.bind_relation("flags", "public");
        bindings.bind_function("helper", "app");
        bindings.bind_sequence("ids", "a:b\u{0}c");
        for path in [
            vec![],
            vec!["public".to_owned()],
            vec![
                "app".to_owned(),
                "x:1\u{0}2".to_owned(),
                "public".to_owned(),
            ],
        ] {
            let names = RoutineNames {
                bindings: bindings.clone(),
                path,
                owners: vec![
                    ("app".to_owned(), "nusadb-root".to_owned()),
                    ("x:1\u{0}2".to_owned(), "o\u{0}:9".to_owned()),
                    ("gone".to_owned(), super::ABSENT_OWNER.to_owned()),
                ],
                reached: vec![
                    (ReadKind::Relation, "app".to_owned(), "t\u{0}:1".to_owned()),
                    (ReadKind::Procedure, "s:2".to_owned(), "load".to_owned()),
                ],
                foreign: vec!["table public.cfg".to_owned(), "a:1\u{0}".to_owned()],
                ..RoutineNames::default()
            };
            assert_eq!(RoutineNames::decode(&names.encode()), Some(names.clone()));
            assert!(RoutineNames::is_complete(&names.encode()));
            let unreadable = RoutineNames {
                frozen: Some(Frozen::Unreadable),
                ..names.clone()
            };
            assert_eq!(RoutineNames::decode(&unreadable.encode()), Some(unreadable));
        }
        // A record noting sequences by identity is marked so, keeps them before its bindings, and
        // reads back with them as a complete record; one noting none is written as before.
        let mut noted = bindings.clone();
        noted.note_identity("app", "ids", SequenceMark { id: 7, made: 41 });
        noted.note_identity("s:1\u{0}", "n\u{1}2", SequenceMark { id: 12, made: 0 });
        // Two sequences that held one id are told apart by the transaction that made them.
        assert_eq!(
            noted.identity_of("app", "ids"),
            Some(SequenceMark { id: 7, made: 41 })
        );
        assert_ne!(
            noted.identity_of("app", "ids"),
            Some(SequenceMark { id: 7, made: 52 })
        );
        let names = RoutineNames {
            bindings: noted,
            path: vec!["public".to_owned()],
            reached: vec![(ReadKind::Sequence, "app".to_owned(), "ids".to_owned())],
            ..RoutineNames::default()
        };
        let text = names.encode();
        assert!(text.starts_with('4'));
        let read = RoutineNames::decode(&text).unwrap();
        assert_eq!(read.bindings.identities(), names.bindings.identities());
        assert!(read.bindings.identities_noted());
        assert_eq!(read.bindings.encode(), names.bindings.encode());
        assert!(RoutineNames::is_complete(&text));
        assert!(RoutineNames::decode_kept(&text).1);
        let plain = RoutineNames {
            bindings: bindings.clone(),
            ..RoutineNames::default()
        };
        assert!(plain.encode().starts_with('3'));
        assert!(
            !RoutineNames::decode(&plain.encode())
                .unwrap()
                .bindings
                .identities_noted()
        );
        // A record of the second form, which did not note absent schemas, reads but is to be
        // completed.
        let second = format!("23:app\u{0}3:app4:root\u{0}{}", bindings.encode());
        let read = RoutineNames::decode(&second).unwrap();
        assert_eq!(
            (read.path, read.owners, read.frozen),
            (
                vec!["app".to_owned()],
                vec![("app".to_owned(), "root".to_owned())],
                None
            )
        );
        assert!(!RoutineNames::is_complete(&second));
        // A record of the first form, which noted no owners, still reads.
        let first = format!("13:app\u{0}{}", bindings.encode());
        let read = RoutineNames::decode(&first).unwrap();
        assert_eq!(
            (read.path, read.owners),
            (vec!["app".to_owned()], Vec::new())
        );
        for bad in [
            "",
            "1",
            "2\u{0}",
            "13:ab\u{0}",
            "1x\u{0}",
            "1\u{0}q1:a1:b",
            "2\u{0}3:app\u{0}",
            "3\u{0}\u{0}",
            "3\u{0}\u{0}\u{0}4:xa\u{0}b\u{0}\u{0}\u{0}",
        ] {
            assert_eq!(RoutineNames::decode(bad), None, "{bad:?}");
        }
    }

    /// The record keeps every binding through text, whatever the names hold, and refuses text it
    /// did not write.
    #[test]
    fn bindings_round_trip_through_their_record() {
        let mut names = NameBindings::default();
        names.bind_relation("prices", "public");
        names.bind_relation("a:b\u{0}c", "s\u{1}2:x");
        names.bind_relation("prices", "shared");
        names.bind_sequence("sq", "app");
        names.bind_type("mood", "app");
        names.bind_type("mood", "other");
        names.bind_type("pair", "public");
        let decoded = NameBindings::decode(&names.encode()).unwrap();
        assert_eq!(decoded, names);
        assert_eq!(decoded.relation_schema("prices"), Some("public"));
        assert_eq!(decoded.relation_schema("a:b\u{0}c"), Some("s\u{1}2:x"));
        assert_eq!(decoded.sequence_schema("sq"), Some("app"));
        assert_eq!(decoded.relation_schema("sq"), None);
        assert_eq!(decoded.type_schema("mood"), Some("app"));
        assert_eq!(decoded.type_schema("pair"), None);
        assert_eq!(NameBindings::decode(""), Some(NameBindings::default()));
        for bad in ["x1:a1:b", "r9:a1:b", "r1:a", "r1:ab:c"] {
            assert_eq!(NameBindings::decode(bad), None, "{bad}");
        }
    }
}
