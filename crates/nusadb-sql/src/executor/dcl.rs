//! Execution of the data-control statements.
//!
//! Everything here writes ordinary rows into the [`crate::rbac`] catalogs inside the statement's
//! transaction, so a `GRANT` in a transaction that later rolls back never took effect — the same
//! guarantee any other write gets, obtained by not doing anything special.
//!
//! Re-checking authority here rather than trusting the analyzer is deliberate. The analyzer runs
//! once and its plan can be cached, but the catalogs it consulted are mutable: a role's membership
//! can change between planning and execution. The checks that matter for escalation — expanding
//! `ALL TABLES IN SCHEMA`, and `SET ROLE` — are therefore made again against the transaction's own
//! snapshot.

use nusadb_core::TxnId;
use nusadb_core::engine::StorageEngine;

use crate::ast::{Grantee, ObjectKind, Privilege};
use crate::error::Error;
use crate::planner::{
    AlterRolePlan, CreateRolePlan, DropRolePlan, GrantPlan, GrantRolePlan, GrantTargetsPlan,
    RevokePlan, RevokeRolePlan, SetRolePlan,
};
use crate::rbac::{self, ColumnGrantRecord, GrantRecord, RoleRecord};

use super::{ExecutionResult, session_ctx};

/// The role the running statement acts as.
fn actor() -> String {
    session_ctx::current_user()
}

/// Expand a plan's targets into concrete objects, resolving the `ALL ... IN SCHEMA` forms against
/// the tables that exist right now.
fn expand_targets(
    targets: &GrantTargetsPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(ObjectKind, String)>, Error> {
    Ok(match targets {
        GrantTargetsPlan::Objects(objects) => {
            objects.iter().map(|o| (o.kind, o.name.clone())).collect()
        },
        GrantTargetsPlan::AllTablesInSchemas(schemas) => {
            require_schemas(schemas, engine)?;
            engine.list_tables_qualified_as_of(txn)?
            .into_iter()
            .filter(|(schema, _)| schemas.contains(schema))
            // The system catalogs are themselves tables of the default schema, but not the
            // schema's tables a wildcard means: they are never included. (Handing out the
            // privilege catalogs would let a grantee rewrite its own grants, and a role other than
            // a superuser may neither grant nor revoke on any of them.)
            .filter(|(_, name)| !name.starts_with(crate::SYSTEM_TABLE_PREFIX))
            .map(|(schema, name)| (ObjectKind::Table, format!("{schema}.{name}")))
            .collect()
        },
        GrantTargetsPlan::AllSequencesInSchemas(schemas) => {
            require_schemas(schemas, engine)?;
            let mut objects = Vec::new();
            for schema in schemas {
                for name in super::ddl::schema_sequences(engine, txn, schema)? {
                    objects.push((ObjectKind::Sequence, name));
                }
            }
            objects
        },
    })
}

/// Whether `schema` exists; the default schema always does.
fn schema_exists(schema: &str, engine: &dyn StorageEngine) -> Result<bool, Error> {
    Ok(schema == nusadb_core::PUBLIC_SCHEMA || engine.lookup_schema(schema)?.is_some())
}

/// Each schema an `ALL ... IN SCHEMA` names must exist.
fn require_schemas(schemas: &[String], engine: &dyn StorageEngine) -> Result<(), Error> {
    for schema in schemas {
        if !schema_exists(schema, engine)? {
            return Err(Error::SchemaNotFound {
                name: schema.clone(),
            });
        }
    }
    Ok(())
}

/// A sequence a `GRANT` or `REVOKE` names must exist: no row is written for a name nothing holds.
fn require_sequence_exists(
    kind: ObjectKind,
    object: &str,
    engine: &dyn StorageEngine,
) -> Result<(), Error> {
    if kind == ObjectKind::Sequence && engine.lookup_sequence(object)?.is_none() {
        if let (Some(schema), _) = crate::analyzer::split_qualified(object)
            && !schema_exists(schema, engine)?
        {
            return Err(Error::SchemaNotFound {
                name: schema.to_owned(),
            });
        }
        return Err(Error::Coded {
            message: format!("sequence \"{object}\" does not exist"),
            sqlstate: "42P01",
        });
    }
    Ok(())
}

/// [`rbac::claim_grants`] of every target of a statement.
fn claim_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    targets: &[(ObjectKind, String)],
) -> Result<(), Error> {
    rbac::claim_grants(
        engine,
        txn,
        targets
            .iter()
            .map(|(kind, object)| (*kind, object.as_str())),
    )
}

/// `GRANT privileges ON objects TO grantees`.
///
/// The grants on each object are claimed first, then read as last committed (plus this
/// transaction's own), whatever the transaction's snapshot. Each grant is recorded as given by
/// the role its grant option comes from (see [`rbac::ResolvedSession::grantor_for`]).
///
/// # Errors
/// [`Error::PermissionDenied`] when the session may not pass on a privilege it named; `40001`
/// while another transaction is changing the grants on one of the objects; propagates storage
/// errors.
pub(super) fn run_grant(
    plan: &GrantPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // `PUBLIC` is no role a grant could be passed on from.
    if plan.with_grant_option && plan.grantees.contains(&Grantee::Public) {
        return Err(Error::Coded {
            message: "grant options can only be granted to roles".to_owned(),
            sqlstate: "0LP01",
        });
    }
    let actor = actor();
    let targets = expand_targets(&plan.targets, engine, txn)?;
    claim_grants(engine, txn, &targets)?;
    let _latest = rbac::LatestReads::begin(engine, txn)?;
    let session = rbac::ResolvedSession::resolve(engine, txn, &actor)?;
    if targets.len() > 1 {
        session.read_ahead(engine, txn, &targets)?;
    }
    // The table-wide grants are recorded together once every object is checked: one pass over the
    // privilege catalog for the whole statement, however many objects it reaches.
    let mut granted = Vec::new();
    for (kind, object) in targets {
        require_sequence_exists(kind, &object, engine)?;
        let wanted = plan
            .privileges
            .clone()
            .unwrap_or_else(|| Privilege::all_for(kind));
        for privilege in wanted {
            if !privilege.applies_to(kind) {
                // Reached only through `ALL PRIVILEGES` over a mixed list, where the expansion is
                // per object kind; an explicitly named mismatch was already refused by the analyzer.
                continue;
            }
            let Some(grantor) = session.grantor_for(engine, txn, kind, &object, privilege)? else {
                return Err(Error::PermissionDenied(format!(
                    "cannot grant {privilege} on {noun} `{object}` — the session neither owns it \
                     nor holds that privilege WITH GRANT OPTION",
                    privilege = privilege.as_str(),
                    noun = kind.noun(),
                )));
            };
            for grantee in &plan.grantees {
                granted.push(GrantRecord {
                    grantee: grantee.clone(),
                    kind,
                    object: object.clone(),
                    privilege,
                    grantor: grantor.clone(),
                    grantable: plan.with_grant_option,
                });
                // Granting a built-in `PUBLIC` privilege back to `PUBLIC` lifts an earlier revoke.
                if *grantee == Grantee::Public {
                    rbac::set_builtin_grant_revoked(engine, txn, kind, &object, privilege, false)?;
                }
            }
        }
        // Column-scoped grants (all targets are tables — the analyzer validated this).
        if kind == ObjectKind::Table {
            for column_privilege in &plan.column_privileges {
                let Some(grantor) = session.grantor_for(
                    engine,
                    txn,
                    ObjectKind::Table,
                    &object,
                    column_privilege.privilege,
                )?
                else {
                    return Err(Error::PermissionDenied(format!(
                        "cannot grant {privilege} on columns of table `{object}` — the session \
                         neither owns it nor holds that privilege WITH GRANT OPTION",
                        privilege = column_privilege.privilege.as_str(),
                    )));
                };
                for column in &column_privilege.columns {
                    for grantee in &plan.grantees {
                        rbac::insert_column_grant(
                            engine,
                            txn,
                            &ColumnGrantRecord {
                                grantee: grantee.clone(),
                                object: object.clone(),
                                column: column.clone(),
                                privilege: column_privilege.privilege,
                                grantor: grantor.clone(),
                                grantable: plan.with_grant_option,
                            },
                        )?;
                    }
                }
            }
        }
    }
    rbac::insert_grants(engine, txn, &granted)?;
    Ok(ExecutionResult::Granted)
}

/// `REVOKE privileges ON objects FROM grantees`.
///
/// `RESTRICT` (the default) refuses when the grantee has passed the privilege on; `CASCADE`
/// removes those dependent grants too, following the chain to its end. As for a `GRANT`, the
/// grants on each object are claimed first and read as last committed, so a grant committed after
/// the transaction's snapshot is revoked and counts as a dependent.
///
/// # Errors
/// [`Error::PermissionDenied`] when the session may not revoke; [`Error::DependentObjects`] when
/// `RESTRICT` meets a dependent grant; `40001` while another transaction is changing the grants
/// on one of the objects.
#[allow(
    clippy::too_many_lines,
    reason = "flat REVOKE: catalog reads for every target, table-wide and column revokes"
)]
pub(super) fn run_revoke(
    plan: &RevokePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let actor = actor();
    let targets = expand_targets(&plan.targets, engine, txn)?;
    claim_grants(engine, txn, &targets)?;
    let _latest = rbac::LatestReads::begin(engine, txn)?;
    let session = rbac::ResolvedSession::resolve(engine, txn, &actor)?;
    // A role that is no superuser is checked against the owner of, and its options on, each
    // target: read them for all the targets at once, not once per target.
    if targets.len() > 1 && !session.is_superuser() {
        session.read_ahead(engine, txn, &targets)?;
    }
    // The table-wide grants on every target are read in one pass, revoked there, and written back
    // together once every object is checked, however many objects the statement reaches.
    let mut book = rbac::GrantBook::load(engine, txn, &targets)?;
    let members = rbac::MemberGrantors::load(engine, txn)?;
    let owners = TargetOwners {
        engine,
        txn,
        targets: &targets,
        read: std::cell::RefCell::new(None),
    };
    for (kind, object) in &targets {
        let (kind, object) = (*kind, object.as_str());
        require_sequence_exists(kind, object, engine)?;
        let wanted = plan
            .privileges
            .clone()
            .unwrap_or_else(|| Privilege::all_for(kind));
        for privilege in wanted {
            if !privilege.applies_to(kind) {
                continue;
            }
            if !session.may_grant(engine, txn, kind, object, privilege)? {
                return Err(Error::PermissionDenied(format!(
                    "cannot revoke {privilege} on {noun} `{object}` — the session neither owns it \
                     nor holds that privilege WITH GRANT OPTION",
                    privilege = privilege.as_str(),
                    noun = kind.noun(),
                )));
            }
            let target = RevokeTarget {
                plan,
                kind,
                object,
                privilege,
                owners: &owners,
                members: &members,
            };
            for grantee in &plan.grantees {
                let mut visited = std::collections::HashSet::new();
                revoke_one(
                    &target,
                    grantee,
                    &mut visited,
                    &mut book,
                    plan.grant_option_for,
                )?;
                // A built-in `PUBLIC` privilege has no catalog row for the revoke to delete, so
                // the revoke is recorded instead. Only the direct form counts: a cascade that
                // happens to reach `PUBLIC` removes the rows it found and nothing more.
                if *grantee == Grantee::Public && !plan.grant_option_for {
                    rbac::set_builtin_grant_revoked(engine, txn, kind, object, privilege, true)?;
                }
            }
        }
        // Column-scoped revokes (all targets are tables — the analyzer validated this).
        if kind == ObjectKind::Table {
            for column_privilege in &plan.column_privileges {
                if !session.may_grant(
                    engine,
                    txn,
                    ObjectKind::Table,
                    object,
                    column_privilege.privilege,
                )? {
                    return Err(Error::PermissionDenied(format!(
                        "cannot revoke {privilege} on columns of table `{object}` — the session \
                         neither owns it nor holds that privilege WITH GRANT OPTION",
                        privilege = column_privilege.privilege.as_str(),
                    )));
                }
                for column in &column_privilege.columns {
                    for grantee in &plan.grantees {
                        if plan.grant_option_for {
                            // Keep the privilege, drop only its grant option — where it exists.
                            let held =
                                rbac::all_column_grants(engine, txn)?.into_iter().find(|g| {
                                    &g.grantee == grantee
                                        && g.object == object
                                        && g.column == *column
                                        && g.privilege == column_privilege.privilege
                                });
                            if let Some(mut grant) = held {
                                grant.grantable = false;
                                rbac::insert_column_grant(engine, txn, &grant)?;
                            }
                        } else {
                            rbac::delete_column_grant(
                                engine,
                                txn,
                                grantee,
                                object,
                                Some(column.as_str()),
                                Some(column_privilege.privilege),
                            )?;
                        }
                    }
                }
            }
        }
    }
    book.apply(engine, txn)?;
    Ok(ExecutionResult::Revoked)
}

/// The parts of a `REVOKE` that stay fixed while the cascade walks from grantee to grantee.
struct RevokeTarget<'a> {
    plan: &'a RevokePlan,
    kind: ObjectKind,
    object: &'a str,
    privilege: Privilege,
    /// The owners of the statement's objects, whose right to grant comes with ownership.
    owners: &'a TargetOwners<'a>,
    /// Who belongs to which role, for the grants an earlier release recorded under a member and
    /// for whether a grantee still holds the option.
    members: &'a rbac::MemberGrantors,
}

/// The owners of a revoke's objects, read as last committed in one pass over the owner catalog the
/// first time one is needed, and only then: only a revoke that reaches a grant passed on, or one an
/// earlier release recorded under a member, needs one.
struct TargetOwners<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    targets: &'a [(ObjectKind, String)],
    read: std::cell::RefCell<Option<std::collections::HashMap<(ObjectKind, String), String>>>,
}

impl TargetOwners<'_> {
    /// The owner of `object`, one of the statement's objects.
    fn of(&self, kind: ObjectKind, object: &str) -> Result<String, Error> {
        let mut read = self.read.borrow_mut();
        if read.is_none() {
            *read = Some(rbac::latest_owners(self.engine, self.txn, self.targets)?);
        }
        read.as_ref()
            .and_then(|owners| owners.get(&(kind, object.to_owned())))
            .map_or_else(
                || rbac::object_owner(self.engine, self.txn, kind, object),
                |owner| Ok(owner.clone()),
            )
    }
}

/// Revoke one (grantee, object, privilege) triple, honouring `GRANT OPTION FOR` and the
/// cascade/restrict behaviour.
///
/// `GRANT OPTION FOR` takes only the option from the grantee it names (`option_only`); what that
/// grantee passed on with the option goes entirely, as everything it passed on goes with a revoke
/// of the privilege itself. What the grantee passed on depends on the grant revoked only when the
/// grantee is left without the option: a grantee that still holds it some other way, the object's
/// owner above all, keeps its grants (see [`rbac::GrantBook::still_holds_option`]), so the cascade
/// stops there and `RESTRICT` does not refuse.
///
/// `visited` guards the cascade against a cycle in the *grantor* graph. A grant is stored as one
/// row per `(grantee, kind, object, privilege)`, so a re-grant re-parents the existing row to the
/// new grantor — two ordinary roles passing a grant option back and forth end up with `a`'s grantor
/// being `b` while `b`'s is `a`. Without the guard the cascade walks that loop forever and
/// overflows the stack, which aborts the process rather than raising a catchable error.
fn revoke_one(
    target: &RevokeTarget,
    grantee: &Grantee,
    visited: &mut std::collections::HashSet<String>,
    book: &mut rbac::GrantBook,
    option_only: bool,
) -> Result<(), Error> {
    if !visited.insert(grantee.as_str().to_owned()) {
        return Ok(());
    }
    let RevokeTarget {
        plan,
        kind,
        object,
        privilege,
        owners,
        members,
    } = *target;
    let mut dependents = book.dependents(grantee, kind, object, privilege);
    // A grant an earlier release recorded under the member who made it through `grantee`'s
    // option depends on that option too.
    let candidates = book.member_candidates(grantee, kind, object, privilege);
    if !candidates.is_empty() {
        let owner = owners.of(kind, object)?;
        dependents.extend(
            candidates
                .into_iter()
                .filter(|g| members.may_have_used(&g.grantor, grantee, &owner)),
        );
    }
    if option_only {
        book.downgrade(grantee, kind, object, privilege);
    } else {
        book.remove(grantee, kind, object, privilege);
    }
    // Asked once the grant is gone: a grantee still holding the option keeps what it passed on.
    if !dependents.is_empty()
        && book.still_holds_option(
            grantee,
            kind,
            object,
            privilege,
            &owners.of(kind, object)?,
            members,
        )
    {
        dependents.clear();
    }
    if !dependents.is_empty() {
        if !plan.cascade {
            return Err(Error::DependentObjects(format!(
                "cannot revoke {privilege} on {noun} `{object}` from `{who}`: it has granted that \
                 privilege to {n} other role(s) — use CASCADE to revoke those too",
                privilege = privilege.as_str(),
                noun = kind.noun(),
                who = grantee.as_str(),
                n = dependents.len(),
            )));
        }
        for dependent in dependents {
            // Recurse so a chain of grant-option handoffs is unwound to its end, not just one link.
            revoke_one(target, &dependent.grantee, visited, book, false)?;
        }
    }
    Ok(())
}

/// `GRANT role TO member [WITH ADMIN OPTION]`.
///
/// # Errors
/// [`Error::Unsupported`] when the grant would close a membership cycle.
pub(super) fn run_grant_role(
    plan: &GrantRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    for role in &plan.roles {
        for member in &plan.members {
            if rbac::would_create_cycle(engine, txn, role, member)? {
                return Err(Error::InvalidStatement(format!(
                    "granting `{role}` to `{member}` would create a membership cycle"
                )));
            }
            rbac::insert_membership(engine, txn, role, member, plan.with_admin_option)?;
        }
    }
    Ok(ExecutionResult::Granted)
}

/// `REVOKE role FROM member`.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn run_revoke_role(
    plan: &RevokeRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    for role in &plan.roles {
        for member in &plan.members {
            if plan.admin_option_for {
                // Keep the membership, drop only the right to pass it on.
                if rbac::all_memberships(engine, txn)?
                    .iter()
                    .any(|e| &e.role == role && &e.member == member)
                {
                    rbac::insert_membership(engine, txn, role, member, false)?;
                }
            } else {
                rbac::delete_membership(engine, txn, role, member)?;
            }
        }
    }
    Ok(ExecutionResult::Revoked)
}

/// `CREATE ROLE | USER`.
///
/// # Errors
/// [`Error::Unsupported`] when the role already exists and `IF NOT EXISTS` was not given.
pub(super) fn run_create_role(
    plan: &CreateRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if rbac::lookup_role(engine, txn, &plan.name)?.is_some() {
        if plan.if_not_exists {
            crate::notice::skipped_existing("42710", &format!("role \"{}\"", plan.name));
            return Ok(ExecutionResult::RoleCreated);
        }
        return Err(Error::ObjectExists(format!(
            "role `{}` already exists",
            plan.name
        )));
    }
    let options = &plan.options;
    rbac::insert_role(
        engine,
        txn,
        &RoleRecord {
            name: plan.name.clone(),
            // Every attribute defaults off except INHERIT, which defaults on: a role granted
            // membership is expected to be able to use it without a `SET ROLE` first.
            superuser: options.superuser.unwrap_or(false),
            login: options.login.unwrap_or(false),
            create_db: options.create_db.unwrap_or(false),
            create_role: options.create_role.unwrap_or(false),
            inherit: options.inherit.unwrap_or(true),
        },
    )?;
    for role in &plan.in_role {
        rbac::insert_membership(engine, txn, role, &plan.name, false)?;
    }
    Ok(ExecutionResult::RoleCreated)
}

/// `DROP ROLE | USER`.
///
/// A role that still owns objects is refused: dropping it would leave those objects owned by a
/// name nothing can resolve, and the safe reading of an unresolvable owner (superuser-only) would
/// silently lock everyone else out of data they could reach a moment earlier.
///
/// # Errors
/// [`Error::Unsupported`] when a named role does not exist (without `IF EXISTS`) or still owns
/// objects.
pub(super) fn run_drop_role(
    plan: &DropRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    for name in &plan.names {
        if rbac::lookup_role(engine, txn, name)?.is_none() {
            if plan.if_exists {
                crate::notice::skipped_missing(&format!("role \"{name}\""));
                continue;
            }
            return Err(Error::ObjectNotFound(format!(
                "role `{name}` does not exist"
            )));
        }
        if let Some(object) = first_object_owned_by(engine, txn, name)? {
            return Err(Error::DependentObjects(format!(
                "cannot drop role `{name}`: it still owns `{object}` — reassign or drop the \
                 objects it owns first"
            )));
        }
        rbac::delete_grants_of_role(engine, txn, name)?;
        rbac::delete_memberships_of(engine, txn, name)?;
        rbac::delete_role_row(engine, txn, name)?;
    }
    Ok(ExecutionResult::RoleDropped)
}

/// The first object `owner` owns, if any — the witness a `DROP ROLE` refusal names.
fn first_object_owned_by(
    engine: &dyn StorageEngine,
    txn: TxnId,
    owner: &str,
) -> Result<Option<String>, Error> {
    for (kind, object) in rbac::objects_owned_by(engine, txn, owner)? {
        if object_exists(engine, txn, kind, &object)? {
            return Ok(Some(object));
        }
    }
    Ok(None)
}

/// Whether the object an ownership row names is still there: a row outlives an object dropped by a
/// path that does not clear it.
fn object_exists(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<bool, Error> {
    Ok(match kind {
        ObjectKind::Table => {
            let (schema, name) = super::ownership::relation_of(object);
            engine.lookup_table_as_of_in(txn, schema, name)?.is_some()
                || super::lookup_view_definition(
                    engine,
                    txn,
                    &crate::analyzer::qualified_display(schema, name),
                )?
                .is_some()
        },
        ObjectKind::Schema => engine.lookup_schema(object)?.is_some(),
        ObjectKind::Database => true,
        ObjectKind::Sequence => engine.lookup_sequence(object)?.is_some(),
        ObjectKind::Function => {
            super::function::lookup_function_definition(engine, txn, object)?.is_some()
        },
        ObjectKind::Procedure => super::procedure::procedure_exists(engine, txn, object)?,
        ObjectKind::Type => super::type_exists(engine, txn, object)?,
    })
}

/// `ALTER ROLE`.
///
/// # Errors
/// [`Error::Unsupported`] when the role does not exist.
pub(super) fn run_alter_role(
    plan: &AlterRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let Some(mut record) = rbac::lookup_role(engine, txn, &plan.name)? else {
        return Err(Error::ObjectNotFound(format!(
            "role `{}` does not exist",
            plan.name
        )));
    };
    let options = &plan.options;
    // An unmentioned attribute keeps its stored value — `ALTER ROLE r NOLOGIN` changes login and
    // nothing else.
    record.superuser = options.superuser.unwrap_or(record.superuser);
    record.login = options.login.unwrap_or(record.login);
    record.create_db = options.create_db.unwrap_or(record.create_db);
    record.create_role = options.create_role.unwrap_or(record.create_role);
    record.inherit = options.inherit.unwrap_or(record.inherit);
    rbac::update_role(engine, txn, &record)?;
    Ok(ExecutionResult::RoleAltered)
}

/// `SET ROLE` / `RESET ROLE`.
///
/// The membership check is made here, against this transaction's snapshot, and not merely in the
/// analyzer: a cached plan must not be able to carry an authorization decision made when the
/// session's memberships were different.
///
/// # Errors
/// [`Error::PermissionDenied`] when the session is not a member of the target role.
pub(super) fn run_set_role(
    plan: &SetRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let Some(role) = &plan.role else {
        return Ok(ExecutionResult::RoleSet(None));
    };
    let actor = actor();
    let permitted = rbac::may_assume_role(engine, txn, &actor, role)?;
    if !permitted {
        return Err(Error::PermissionDenied(format!(
            "cannot SET ROLE to `{role}` — the session is not a member of it"
        )));
    }
    Ok(ExecutionResult::RoleSet(Some(role.clone())))
}
