//! The names a view's body reads, resolved as they were when the view was made.
//!
//! A view keeps its body as text and is analyzed again wherever it is read. The search path the
//! body was written under is recorded with it, and the body is analyzed under [`ViewPath`]: an
//! unqualified name resolves through that path alone, never through the search path or the
//! temporary tables of the session that reads the view, so a view reads the relations it read when
//! it was made whoever reads it. Everything else, privileges and row-level security among it, is
//! the wrapped catalog's answer. A view an earlier release made has no record and is read as it
//! always was.

use nusadb_core::TableSchema;

use super::{Catalog, FunctionDef, IndexInfo, PolicyDef, PruneConstraint};
use crate::ast::{ObjectKind, Privilege, TriggerEvent};
use crate::error::Error;

/// The catalog a view's body is analyzed under (see the module docs).
pub(super) struct ViewPath<'a> {
    inner: &'a dyn Catalog,
    /// The search path the view was made under, with no temporary schema.
    path: Vec<String>,
}

impl<'a> ViewPath<'a> {
    /// The catalog for a view made under `path`.
    pub(super) const fn new(inner: &'a dyn Catalog, path: Vec<String>) -> Self {
        Self { inner, path }
    }
}

impl Catalog for ViewPath<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        self.inner.catalog_for_stored_sql()
    }
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        // A bare name resolves through the view's own path, as the analyzer resolves it.
        if super::split_qualified(name).0.is_some() {
            return self.inner.lookup_table(name);
        }
        for schema in &self.path {
            if let Some(table) = self.inner.lookup_table_in(schema, name)? {
                return Ok(Some(table));
            }
        }
        Ok(None)
    }
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        self.inner.lookup_table_in(schema, name)
    }
    fn search_path(&self) -> Vec<String> {
        self.path.clone()
    }
    fn current_schema(&self) -> String {
        self.path
            .first()
            .cloned()
            .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned())
    }
    fn temp_schema(&self) -> Option<String> {
        // A view reads what it read when it was made, never a temporary table of the session
        // reading it.
        None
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
    fn lookup_view_search_path(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<Vec<String>>, Error> {
        self.inner.lookup_view_search_path(key, definition)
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
    fn is_superuser(&self) -> bool {
        self.inner.is_superuser()
    }
    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error> {
        self.inner.rls_enabled(schema, name)
    }
    fn current_user(&self) -> String {
        self.inner.current_user()
    }
    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        self.inner.prepared_transactions()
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
