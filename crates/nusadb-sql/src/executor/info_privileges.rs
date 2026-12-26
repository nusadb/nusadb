//! `information_schema.column_privileges` and `information_schema.schema_privileges`.
//!
//! Both list the privileges granted, each with its grantor, grantee and whether it may be passed
//! on, under the rule `information_schema.table_privileges` follows: a superuser sees every row,
//! any other role the rows whose grantee is `PUBLIC` or a role it acts as, and the rows a role it
//! acts as granted. An owner holds every privilege on what it owns without a grant; those are
//! listed too, as granted by the owner to itself with the grant option, to the owner, a role that
//! acts as the owner, and a superuser ([`owned_relations`]).

use std::collections::BTreeSet;

use super::*;
use crate::ast::{Grantee, ObjectKind, Privilege};

/// The privileges a column can be granted.
const COLUMN_PRIVILEGES: [Privilege; 4] = [
    Privilege::Select,
    Privilege::Insert,
    Privilege::Update,
    Privilege::References,
];

/// Who the session is, for the visibility rule.
struct Viewer {
    superuser: bool,
    effective: BTreeSet<String>,
    /// The keys an earlier release could give to two objects, whose grants only a superuser sees.
    ambiguous: Option<std::sync::Arc<crate::executor::AmbiguousKeys>>,
}

impl Viewer {
    fn current(engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        let user = super::session_ctx::current_user();
        let superuser = crate::rbac::principal(engine, txn, &user)?.superuser;
        Ok(Self {
            superuser,
            effective: crate::rbac::effective_roles(engine, txn, &user)?
                .into_iter()
                .collect(),
            ambiguous: if superuser {
                None
            } else {
                super::ambiguous_keys::of(engine)
            },
        })
    }

    /// Whether the session sees a grant from `grantor` to `grantee` on the `kind` object `object`.
    fn sees(&self, grantor: &str, grantee: &Grantee, kind: ObjectKind, object: &str) -> bool {
        if self
            .ambiguous
            .as_ref()
            .is_some_and(|keys| keys.contains(kind, object))
        {
            return false;
        }
        self.superuser
            || matches!(grantee, Grantee::Public)
            || matches!(grantee, Grantee::Role(role) if self.effective.contains(role))
            || self.effective.contains(grantor)
    }
}

fn yes_no(flag: bool) -> ast::Value {
    ast::Value::Text(if flag { "YES" } else { "NO" }.to_owned())
}

/// A table or plain view whose owner's privileges the session sees: its owner, schema and name,
/// and the key it is owned and granted under.
pub(super) struct OwnedRelation {
    pub(super) owner: String,
    pub(super) schema: String,
    pub(super) name: String,
}

/// The tables and plain views whose owner's privileges the session sees, in no set order: all of
/// them for a superuser, else those whose owner is a role the session acts as. The owner is the one
/// a privilege decision reads, so each row stands for privileges the owner holds. A materialized
/// view is not listed, as the reference lists none in these views; a system catalog neither.
pub(super) fn owned_relations(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<OwnedRelation>, Error> {
    let viewer = Viewer::current(engine, txn)?;
    let attributed = super::object_schema::load(engine, txn)?;
    let matviews: BTreeSet<(String, String)> =
        super::ddl::scan_text_catalog(engine, txn, super::MATVIEW_CATALOG, &[2])?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .map(|key| {
                super::object_schema::default_schema_split(
                    &attributed,
                    super::object_schema::MATVIEW,
                    &key,
                )
            })
            .collect();
    // (schema, name, key)
    let mut relations: Vec<(String, String, String)> = Vec::new();
    for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
        let matview = matviews.contains(&(schema.clone(), name.clone()));
        if name.starts_with(crate::SYSTEM_TABLE_PREFIX) || matview {
            continue;
        }
        let key = format!("{schema}.{name}");
        relations.push((schema, name, key));
    }
    for row in super::ddl::scan_text_catalog(engine, txn, super::VIEW_CATALOG, &[2])? {
        if let Some(key) = row.first() {
            let (schema, name) = super::ops::split_view_key(&attributed, key);
            relations.push((schema, name, super::ownership::view_object(key)));
        }
    }
    let objects: Vec<(ObjectKind, String)> = relations
        .iter()
        .map(|(_, _, key)| (ObjectKind::Table, key.clone()))
        .collect();
    let owners = crate::rbac::decided_owners(engine, txn, &objects)?;
    Ok(relations
        .into_iter()
        .zip(owners)
        .filter(|((_, _, key), owner)| {
            viewer.sees(owner, &Grantee::Role(owner.clone()), ObjectKind::Table, key)
        })
        .map(|((schema, name, _), owner)| OwnedRelation {
            owner,
            schema,
            name,
        })
        .collect())
}

/// `information_schema.column_privileges`: one row per privilege on a column, from a grant on the
/// column (`GRANT SELECT (email) ON customers TO ...`) or from a grant of `SELECT`, `INSERT`,
/// `UPDATE` or `REFERENCES` on its whole table, which covers each of its columns, and the owner's
/// own privileges on each column of a table or view.
pub(super) fn column_privileges(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let viewer = Viewer::current(engine, txn)?;
    // (grantor, grantee, schema, table, column, privilege, grantable), deduplicated and ordered.
    let mut out: BTreeSet<(String, String, String, String, String, &'static str, bool)> =
        BTreeSet::new();
    for grant in crate::rbac::all_column_grants(engine, txn)? {
        if !viewer.sees(
            &grant.grantor,
            &grant.grantee,
            ObjectKind::Table,
            &grant.object,
        ) {
            continue;
        }
        let (schema, table) = split_object(&grant.object);
        out.insert((
            grant.grantor,
            grant.grantee.as_str().to_owned(),
            schema.to_owned(),
            table.to_owned(),
            grant.column,
            grant.privilege.as_str(),
            grant.grantable,
        ));
    }
    for grant in crate::rbac::all_grants(engine, txn)? {
        if grant.kind != ObjectKind::Table
            || !COLUMN_PRIVILEGES.contains(&grant.privilege)
            || !viewer.sees(&grant.grantor, &grant.grantee, grant.kind, &grant.object)
        {
            continue;
        }
        let (schema, table) = split_object(&grant.object);
        for column in relation_columns(engine, txn, schema, table)? {
            out.insert((
                grant.grantor.clone(),
                grant.grantee.as_str().to_owned(),
                schema.to_owned(),
                table.to_owned(),
                column,
                grant.privilege.as_str(),
                grant.grantable,
            ));
        }
    }
    let owned = owned_relations(engine, txn)?;
    // The owner holds every privilege with the grant option, so a grant it recorded to itself
    // says nothing more, and one without the option would contradict it.
    let owned_keys: std::collections::HashSet<(&str, &str, &str)> = owned
        .iter()
        .map(|o| (o.owner.as_str(), o.schema.as_str(), o.name.as_str()))
        .collect();
    out.retain(|(grantor, grantee, schema, name, ..)| {
        grantor != grantee
            || !owned_keys.contains(&(grantor.as_str(), schema.as_str(), name.as_str()))
    });
    for owned in &owned {
        for column in relation_columns(engine, txn, &owned.schema, &owned.name)? {
            for privilege in COLUMN_PRIVILEGES {
                out.insert((
                    owned.owner.clone(),
                    owned.owner.clone(),
                    owned.schema.clone(),
                    owned.name.clone(),
                    column.clone(),
                    privilege.as_str(),
                    true,
                ));
            }
        }
    }
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    Ok(out
        .into_iter()
        .map(
            |(grantor, grantee, schema, table, column, privilege, grantable)| {
                vec![
                    ast::Value::Text(grantor),
                    ast::Value::Text(grantee),
                    catalog.clone(),
                    ast::Value::Text(schema),
                    ast::Value::Text(table),
                    ast::Value::Text(column),
                    ast::Value::Text(privilege.to_owned()),
                    yes_no(grantable),
                ]
            },
        )
        .collect())
}

/// `information_schema.schema_privileges`: one row per privilege (`USAGE`, `CREATE`) granted on a
/// schema, including the `CREATE` on `public` every role holds through `PUBLIC` until it is revoked.
pub(super) fn schema_privileges(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let viewer = Viewer::current(engine, txn)?;
    let mut out: BTreeSet<(String, String, String, &'static str, bool)> = BTreeSet::new();
    for grant in crate::rbac::all_grants(engine, txn)? {
        if grant.kind != ObjectKind::Schema
            || !viewer.sees(&grant.grantor, &grant.grantee, grant.kind, &grant.object)
        {
            continue;
        }
        out.insert((
            grant.grantor,
            grant.grantee.as_str().to_owned(),
            grant.object,
            grant.privilege.as_str(),
            grant.grantable,
        ));
    }
    let public = nusadb_core::PUBLIC_SCHEMA;
    // The built-in grant is listed while it holds, unless a `GRANT CREATE ON SCHEMA public TO
    // PUBLIC` recorded it as a grant of its own, which is listed above.
    let granted = out.iter().any(|(_, grantee, schema, privilege, _)| {
        grantee == Grantee::Public.as_str()
            && schema == public
            && *privilege == Privilege::Create.as_str()
    });
    if !granted
        && !crate::rbac::builtin_grant_revoked(
            engine,
            txn,
            ObjectKind::Schema,
            public,
            Privilege::Create,
        )?
    {
        out.insert((
            crate::BOOTSTRAP_SUPERUSER.to_owned(),
            Grantee::Public.as_str().to_owned(),
            public.to_owned(),
            Privilege::Create.as_str(),
            false,
        ));
    }
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    Ok(out
        .into_iter()
        .map(|(grantor, grantee, schema, privilege, grantable)| {
            vec![
                ast::Value::Text(grantor),
                ast::Value::Text(grantee),
                catalog.clone(),
                ast::Value::Text(schema),
                ast::Value::Text(privilege.to_owned()),
                yes_no(grantable),
            ]
        })
        .collect())
}

/// The schema and the name a grant's `schema.name` object names.
fn split_object(object: &str) -> (&str, &str) {
    object
        .split_once('.')
        .unwrap_or((nusadb_core::PUBLIC_SCHEMA, object))
}

/// The column names of the table or plain view `schema.name`; none when it is gone.
fn relation_columns(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Vec<String>, Error> {
    if let Some(table) = engine.lookup_table_as_of_in(txn, schema, name)? {
        return Ok(table.columns.into_iter().map(|c| c.name).collect());
    }
    Ok(super::info_columns::view_columns(engine, txn, schema, name)
        .map(|columns| columns.into_iter().map(|c| c.name).collect())
        .unwrap_or_default())
}

/// Whether the session may see that a view uses the table or view owned under `object`: a
/// superuser, or a member of the used relation's owner, as the reference shows it.
fn owns_used(
    session: &crate::rbac::ResolvedSession,
    engine: &dyn StorageEngine,
    txn: TxnId,
    object: &str,
) -> Result<bool, Error> {
    Ok(session.is_superuser() || session.owns_object(engine, txn, ObjectKind::Table, object)?)
}

/// `information_schema.view_table_usage` (`view_column_usage` with `columns`): one row per table
/// or view a plain view's own text reads (per column it reads of a table or view), resolved the
/// way the engine reads the view, for the used relations the session owns.
pub(super) fn view_usage(
    engine: &dyn StorageEngine,
    txn: TxnId,
    columns: bool,
) -> Result<Vec<Row>, Error> {
    let user = super::session_ctx::current_user();
    let session = crate::rbac::ResolvedSession::resolve(engine, txn, &user)?;
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    let attributed = super::object_schema::load(engine, txn)?;
    // (view schema, view name, used schema, used name, column, the used relation's owner key).
    let mut used: BTreeSet<(String, String, String, String, String, String)> = BTreeSet::new();
    for (schema, name, reads) in super::column_deps::view_reads(engine, txn)? {
        let table = |id: nusadb_core::TableId| -> Result<Option<(String, String)>, Error> {
            // A system catalog is not a relation a view is listed as using.
            Ok(super::dml::schema_by_id(engine, txn, id)?
                .filter(|t| !t.name.starts_with(crate::SYSTEM_TABLE_PREFIX))
                .map(|t| (t.schema, t.name)))
        };
        let mut add = |(t_schema, t_name): (String, String), object: String, column: String| {
            used.insert((
                schema.clone(),
                name.clone(),
                t_schema,
                t_name,
                column,
                object,
            ));
        };
        let table_key = |(t_schema, t_name): &(String, String)| format!("{t_schema}.{t_name}");
        if columns {
            for (id, column) in &reads.columns {
                if let Some(relation) = table(*id)? {
                    let object = table_key(&relation);
                    add(relation, object, column.clone());
                }
            }
            for (key, column) in &reads.view_columns {
                add(
                    super::ops::split_view_key(&attributed, key),
                    super::ownership::view_object(key),
                    column.clone(),
                );
            }
        } else {
            for id in &reads.tables {
                if let Some(relation) = table(*id)? {
                    let object = table_key(&relation);
                    add(relation, object, String::new());
                }
            }
            for key in &reads.views {
                add(
                    super::ops::split_view_key(&attributed, key),
                    super::ownership::view_object(key),
                    String::new(),
                );
            }
        }
    }
    let mut out = BTreeSet::new();
    for (schema, name, t_schema, t_name, column, object) in used {
        if owns_used(&session, engine, txn, &object)? {
            out.insert((schema, name, t_schema, t_name, column));
        }
    }
    Ok(out
        .into_iter()
        .map(|(schema, name, t_schema, t_name, column)| {
            let mut row = vec![
                catalog.clone(),
                ast::Value::Text(schema),
                ast::Value::Text(name),
                catalog.clone(),
                ast::Value::Text(t_schema),
                ast::Value::Text(t_name),
            ];
            if columns {
                row.push(ast::Value::Text(column));
            }
            row
        })
        .collect())
}
