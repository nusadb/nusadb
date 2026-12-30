//! Access checks for the tables a query reads through the table it names.
//!
//! A query on an inheritance or partitioned parent (without `ONLY`) also reads the rows of the
//! tables below it. Those tables are reached through the parent: the query's privileges were
//! checked on the parent, the table it names, and row-level security applies the parent's policies
//! to every row, wherever the row is stored. The read is expanded into one generated
//! `SELECT <columns> FROM ONLY <table>` branch per table, and [`ViaParent`] is the catalog those
//! branches are analyzed under: it answers the privilege questions about the branch tables as
//! granted (the enclosing query checks its column reads against the parent, and a generated read of
//! every column is not one of them) and reports no row-level security for them,
//! because the caller adds the parent's policies to every branch itself, built under the plain
//! catalog. Everything else is the wrapped catalog's answer.
//!
//! The answers are keyed by table name, so the wrapper is only ever handed a generated branch: one
//! that names its own table and nothing else (no subquery, function call or view), and a policy
//! predicate is never analyzed under it. Any other reference to a table, including the same
//! partition named elsewhere in the statement or in a policy, is analyzed under the plain catalog
//! and checks that table's own privileges and policies. An `UPDATE` or `DELETE` on a parent does not
//! use this wrapper at all: each of its per-table sub-plans takes the parent's privileges and
//! policies for its target alone (see `analyze_update_stmt`).

use std::collections::HashSet;

use nusadb_core::TableSchema;

use super::{Catalog, FunctionDef, IndexInfo, PolicyDef, PruneConstraint};
use crate::ast::{ObjectKind, Privilege, TriggerEvent};
use crate::error::Error;

/// The catalog the branches of a parent's expansion are analyzed under (see the module docs).
pub(super) struct ViaParent<'a> {
    inner: &'a dyn Catalog,
    /// The branch tables, as `(schema, name)`: the parent and the reached tables. Their row-level
    /// security is the parent's, which the caller applies to every branch.
    branches: HashSet<(String, String)>,
    /// The privilege-catalog keys (`schema.name`) whose privileges count as checked.
    covered: HashSet<String>,
}

impl<'a> ViaParent<'a> {
    /// The catalog for the branches over `parent` and the tables `reached` through it
    /// (schema-qualified edge keys, bare in `public`).
    pub(super) fn new(inner: &'a dyn Catalog, parent: &TableSchema, reached: &[String]) -> Self {
        let mut branches: HashSet<(String, String)> = reached
            .iter()
            .map(|key| {
                let (schema, name) = super::split_qualified(key);
                (
                    schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned(),
                    name.to_owned(),
                )
            })
            .collect();
        let mut covered: HashSet<String> = branches
            .iter()
            .map(|(schema, name)| format!("{schema}.{name}"))
            .collect();
        covered.insert(format!("{}.{}", parent.schema, parent.name));
        branches.insert((parent.schema.clone(), parent.name.clone()));
        Self {
            inner,
            branches,
            covered,
        }
    }
}

impl Catalog for ViaParent<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        self.inner.catalog_for_stored_sql()
    }
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        self.inner.lookup_table(name)
    }
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        self.inner.lookup_table_in(schema, name)
    }
    fn search_path(&self) -> Vec<String> {
        self.inner.search_path()
    }
    fn routine_path(&self) -> Option<Vec<String>> {
        self.inner.routine_path()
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
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        self.inner.lookup_view_bindings(key, definition)
    }
    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &crate::PolicyDef,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        self.inner.lookup_policy_bindings(schema, table, policy)
    }
    fn bound_relation(&self, name: &str) -> Option<String> {
        self.inner.bound_relation(name)
    }
    fn bound_sequence(&self, name: &str) -> Option<String> {
        self.inner.bound_sequence(name)
    }
    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, Error> {
        self.inner.sequence_in(schema, name)
    }
    fn sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::analyzer::SequenceMark>, Error> {
        self.inner.sequence_id(schema, name)
    }
    fn recorded_sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Option<crate::analyzer::SequenceMark> {
        self.inner.recorded_sequence_id(schema, name)
    }
    fn notes_sequences(&self) -> bool {
        self.inner.notes_sequences()
    }
    fn lookup_function(&self, name: &str) -> Result<Option<FunctionDef>, Error> {
        self.inner.lookup_function(name)
    }
    fn lookup_function_in(&self, schema: &str, name: &str) -> Result<Option<FunctionDef>, Error> {
        self.inner.lookup_function_in(schema, name)
    }
    fn bound_function(&self, name: &str) -> Option<String> {
        self.inner.bound_function(name)
    }
    fn bound_type(&self, name: &str) -> Option<String> {
        self.inner.bound_type(name)
    }
    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<super::ProcedureDef>, Error> {
        self.inner.lookup_procedure(schema, name)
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
        // The parent's policies are added to every branch by the caller, under the plain catalog.
        if self
            .branches
            .contains(&(schema.to_owned(), name.to_owned()))
        {
            return Ok(false);
        }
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
        if kind == ObjectKind::Table && self.covered.contains(object) {
            return Ok(true);
        }
        self.inner.has_privilege(kind, object, privilege)
    }
    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        if self.covered.contains(object) {
            return Ok(true);
        }
        self.inner.has_column_privilege(object, column, privilege)
    }
    fn has_any_column_privilege(&self, object: &str, privilege: Privilege) -> Result<bool, Error> {
        if self.covered.contains(object) {
            return Ok(true);
        }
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
