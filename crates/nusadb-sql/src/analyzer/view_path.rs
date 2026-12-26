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

use super::{Catalog, FunctionDef, IndexInfo, PolicyDef, PruneConstraint};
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
}

impl NameBindings {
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

    fn find<'a>(entries: &'a [(String, String)], name: &str) -> Option<&'a str> {
        entries
            .iter()
            .find(|(bound, _)| bound == name)
            .map(|(_, schema)| schema.as_str())
    }

    /// The function and type bindings alone: what a definition whose relations are recorded
    /// another way keeps of its names.
    #[must_use]
    pub fn functions_only(&self) -> Self {
        Self {
            functions: self.functions.clone(),
            types: self.types.clone(),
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

    /// These bindings with the type bindings of `other` added where these hold none of the name.
    #[must_use]
    pub fn with_types_of(mut self, other: &Self) -> Self {
        for (name, schema) in &other.types {
            self.bind_type(name, schema);
        }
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
}

impl Default for RoutineNames {
    /// No bindings, and the default schema alone.
    fn default() -> Self {
        Self {
            bindings: NameBindings::default(),
            path: vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
        }
    }
}

/// The mark a routine record starts with, so text of another form is told from it.
const ROUTINE_RECORD: char = '1';

impl RoutineNames {
    /// The record as text: the mark `1`, each schema of the path written as its byte
    /// length, a colon, and the bytes, then a NUL and the [`NameBindings::encode`] text.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut out = String::from(ROUTINE_RECORD);
        for schema in &self.path {
            out.push_str(&schema.len().to_string());
            out.push(':');
            out.push_str(schema);
        }
        out.push('\u{0}');
        out.push_str(&self.bindings.encode());
        out
    }

    /// The record [`encode`](Self::encode) wrote, or `None` for text it did not write.
    #[must_use]
    pub fn decode(text: &str) -> Option<Self> {
        let mut path = Vec::new();
        let mut rest = text.strip_prefix(ROUTINE_RECORD)?;
        loop {
            if let Some(bindings) = rest.strip_prefix('\u{0}') {
                return Some(Self {
                    bindings: NameBindings::decode(bindings)?,
                    path,
                });
            }
            let (len, tail) = rest.split_once(':')?;
            let len: usize = len.parse().ok()?;
            path.push(tail.get(..len)?.to_owned());
            rest = tail.get(len..)?;
        }
    }
}

/// Run `work` as the analysis of a routine body whose names `names` hold, over `inner`, with the
/// catalog that resolves them (see [`Bound::routine_body`]). `temporary_last` lets a name the
/// record and the path do not hold be found in the session's temporary schema (a procedure's
/// body).
pub(super) fn in_routine_body_of<R>(
    inner: &dyn Catalog,
    names: &Arc<RoutineNames>,
    temporary_last: bool,
    work: impl FnOnce(&dyn Catalog) -> R,
) -> R {
    let mark = super::new_body_mark();
    let bound = Bound::routine_body(inner, Arc::clone(names), mark, temporary_last);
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

/// The bare type name a "type ... does not exist" message names, quoted with a backquote or a
/// double quote; `None` for any other message or a qualified name.
fn missing_type_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("type ")?;
    let quote = rest.chars().next().filter(|c| matches!(c, '`' | '"'))?;
    let (name, _) = rest[1..].split_once(quote)?;
    (!name.contains('.')).then_some(name)
}

/// What a [`Bound`] made for a routine body resolves through.
struct Body {
    /// The mark of the body (see [`super::routine_body`]): the catalog answers for the body's own
    /// names only while it is the one analyzed.
    mark: u64,
    /// The record: the bindings and the schemas a name the bindings do not hold is looked up in.
    names: Arc<RoutineNames>,
    /// Whether the session's temporary schema is looked in after the path.
    temporary_last: bool,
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
        temporary_last: bool,
    ) -> Self {
        Self {
            inner,
            names: NameBindings::default(),
            in_default_schema: false,
            body: Some(Body {
                mark,
                names,
                temporary_last,
            }),
        }
    }

    /// The body this catalog resolves the names of, while they are the ones analyzed.
    fn answering_body(&self) -> Option<&Body> {
        self.body
            .as_ref()
            .filter(|body| super::routine_body() == Some(body.mark))
    }

    /// The session's temporary schema, when the body looks in it after its path.
    fn temporary_after(&self, body: &Body) -> Option<String> {
        if body.temporary_last {
            self.inner.temp_schema()
        } else {
            None
        }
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
            return Some(schema.clone());
        }
        if let Some(temp) = self.temporary_after(body)
            && !matches!(self.inner.lookup_table_in(&temp, name), Ok(None))
        {
            return Some(temp);
        }
        if super::recording_bindings_now() {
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
            return Some(schema.clone());
        }
        if let Some(temp) = self.temporary_after(body)
            && holds(&temp)
        {
            return Some(temp);
        }
        if super::recording_bindings_now() {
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
            return Some(schema.clone());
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
        if super::split_qualified(name).0.is_some() {
            return self.inner.lookup_table(name);
        }
        if let Some(body) = self.answering_body() {
            return self
                .body_relation(body, name)
                .map_or(Ok(None), |schema| self.inner.lookup_table_in(&schema, name));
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
        self.inner.lookup_table_in(schema, name)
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
        self.inner.lookup_function_in(schema, name)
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
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
        self.inner.lookup_procedure(schema, name)
    }
    // For a definition, a name the record does not hold resolves as the reader resolves it (see
    // `in_default_schema`); for a routine body, through the path it keeps.
    fn search_path(&self) -> Vec<String> {
        if let Some(body) = self.answering_body() {
            let mut path = body.path().to_vec();
            path.extend(self.temporary_after(body));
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
        self.inner.lookup_view(name)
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
        self.inner.sequence_in(schema, name)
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
                    return Ok(Some(found));
                }
            }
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
        self.inner.type_schema(key)
    }
    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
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
}

#[cfg(test)]
mod tests {
    use super::{NameBindings, RoutineNames};

    /// A routine's record keeps its path and bindings through text, whatever the names hold, and
    /// refuses text it did not write.
    #[test]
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
            };
            assert_eq!(RoutineNames::decode(&names.encode()), Some(names));
        }
        for bad in ["", "1", "2\u{0}", "13:ab\u{0}", "1x\u{0}", "1\u{0}q1:a1:b"] {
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
