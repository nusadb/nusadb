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
//! The record is the definition's own: the body of a SQL function the definition calls resolves
//! its names where it is called, through the session's search path, as in a statement that calls
//! the function directly ([`in_routine_body`](super::in_routine_body)).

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

/// The catalog a stored definition is analyzed under (see the module docs).
pub(super) struct Bound<'a> {
    inner: &'a dyn Catalog,
    names: NameBindings,
    /// Whether a relation or sequence name the record does not hold means the default schema's
    /// object of that name (a definition made without a record whose names must still not follow
    /// the reader's path); otherwise it resolves as the reader resolves it.
    in_default_schema: bool,
}

impl<'a> Bound<'a> {
    /// The catalog for a definition whose names were bound as `names` record.
    pub(super) const fn new(inner: &'a dyn Catalog, names: NameBindings) -> Self {
        Self {
            inner,
            names,
            in_default_schema: false,
        }
    }

    /// The catalog for a definition made without a record: every unqualified name means the
    /// default schema's object of that name.
    pub(super) fn in_default_schema(inner: &'a dyn Catalog) -> Self {
        Self {
            inner,
            names: NameBindings::default(),
            in_default_schema: true,
        }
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
        self.relation(name).map_or_else(
            || self.inner.lookup_table(name),
            |schema| self.inner.lookup_table_in(schema, name),
        )
    }
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        self.inner.lookup_table_in(schema, name)
    }
    fn bound_relation(&self, name: &str) -> Option<String> {
        self.relation(name).map(str::to_owned)
    }
    fn bound_sequence(&self, name: &str) -> Option<String> {
        self.sequence(name).map(str::to_owned)
    }
    fn bound_function(&self, name: &str) -> Option<String> {
        self.function(name).map(str::to_owned)
    }
    fn bound_type(&self, name: &str) -> Option<String> {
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
        self.inner.lookup_procedure(schema, name)
    }
    // A name the record does not hold resolves as the reader resolves it (see `in_default_schema`).
    fn search_path(&self) -> Vec<String> {
        self.inner.search_path()
    }
    fn current_schema(&self) -> String {
        self.inner.current_schema()
    }
    fn temp_schema(&self) -> Option<String> {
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
    use super::NameBindings;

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
