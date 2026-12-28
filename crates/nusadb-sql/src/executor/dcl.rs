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
use nusadb_core::engine::{RowLockMode, StorageEngine};

use crate::ast::{Grantee, ObjectKind, Privilege};
use crate::error::Error;
use crate::planner::{
    AlterRolePlan, CreateRolePlan, DropRolePlan, GrantPlan, GrantRolePlan, GrantTargetsPlan,
    RenameRolePlan, RevokePlan, RevokeRolePlan, SetRolePlan,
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
    // Nothing in another session's temporary schema is granted or revoked, nor the schema itself.
    match targets {
        GrantTargetsPlan::Objects(objects) => {
            for object in objects {
                if object.kind == ObjectKind::Schema {
                    super::temp_schemas::check_pinned(engine, txn, &object.name)?;
                } else {
                    super::temp_schemas::check_key_pinned(engine, txn, &object.name)?;
                }
            }
        },
        GrantTargetsPlan::AllTablesInSchemas(schemas)
        | GrantTargetsPlan::AllSequencesInSchemas(schemas) => {
            for schema in schemas {
                super::temp_schemas::check_pinned(engine, txn, schema)?;
            }
        },
    }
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

/// Hold the name of every role a grant goes to, shared (see [`rbac::claim_role_names`]), then
/// check that each still exists as last committed. A role another transaction is creating,
/// dropping or renaming is refused with `40001`, so no grant is left under a name no role has.
fn claim_grantees(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grantees: &[Grantee],
) -> Result<(), Error> {
    let roles = || {
        grantees.iter().filter_map(|grantee| match grantee {
            Grantee::Role(name) => Some(name.as_str()),
            Grantee::Public => None,
        })
    };
    rbac::claim_role_names(engine, txn, roles(), RowLockMode::Shared)?;
    for name in roles() {
        if !rbac::role_exists(engine, txn, name)? {
            return Err(Error::ObjectNotFound(format!(
                "role `{name}` does not exist"
            )));
        }
    }
    Ok(())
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
    claim_grantees(engine, txn, &plan.grantees)?;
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
                    "cannot grant {privilege} on {noun} `{object}`; the session neither owns it \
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
                        "cannot grant {privilege} on columns of table `{object}`; the session \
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
    claim_grantees(engine, txn, &plan.grantees)?;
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
                    "cannot revoke {privilege} on {noun} `{object}`; the session neither owns it \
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
                revoke_one(&target, grantee, &mut book, plan.grant_option_for)?;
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
                        "cannot revoke {privilege} on columns of table `{object}`; the session \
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
/// of the privilege itself. What goes is what the revoke leaves with nothing to rest on (see
/// [`rbac::GrantBook::abandoned`]): a grantee that still holds the option through a grant that
/// does not itself depend on the revoked one, or by right as the owner, keeps its grants, so
/// `RESTRICT` does not refuse; an option passed back to it along a loop does not count.
///
/// A grant is stored as one row per `(grantee, kind, object, privilege)`, so a re-grant re-parents
/// the existing row to the new grantor, and two roles passing a grant option back and forth end up
/// each recorded as the other's grantor. The walk takes each grant once, so such a loop ends.
fn revoke_one(
    target: &RevokeTarget,
    grantee: &Grantee,
    book: &mut rbac::GrantBook,
    option_only: bool,
) -> Result<(), Error> {
    let RevokeTarget {
        plan,
        kind,
        object,
        privilege,
        owners,
        members,
    } = *target;
    let lost_option = book.holds_option(grantee, kind, object, privilege);
    if option_only {
        book.downgrade(grantee, kind, object, privilege);
    } else {
        book.remove(grantee, kind, object, privilege);
    }
    let abandoned = book.abandoned(
        grantee,
        lost_option,
        (kind, object, privilege),
        || owners.of(kind, object),
        members,
    )?;
    if abandoned.is_empty() {
        return Ok(());
    }
    if !plan.cascade {
        return Err(Error::DependentObjects(format!(
            "cannot revoke {privilege} on {noun} `{object}` from `{who}`: {n} other grant(s) of \
             that privilege depend on it; use CASCADE to revoke those too",
            privilege = privilege.as_str(),
            noun = kind.noun(),
            who = grantee.as_str(),
            n = abandoned.len(),
        )));
    }
    for grant in abandoned {
        book.remove(&grant.grantee, kind, object, privilege);
    }
    Ok(())
}

/// Hold the names on both sides of the memberships a statement writes, shared (see
/// [`rbac::claim_role_names`]), then check that every one of them still exists as last committed.
/// A role dropped before is reported missing; one another transaction is creating or dropping is
/// refused with `40001`.
fn claim_membership_sides(
    engine: &dyn StorageEngine,
    txn: TxnId,
    roles: &[String],
    members: &[String],
) -> Result<(), Error> {
    rbac::claim_role_names(
        engine,
        txn,
        roles.iter().chain(members).map(String::as_str),
        RowLockMode::Shared,
    )?;
    for name in roles.iter().chain(members) {
        if !rbac::role_exists(engine, txn, name)? {
            return Err(Error::ObjectNotFound(format!(
                "role `{name}` does not exist"
            )));
        }
    }
    Ok(())
}

/// `GRANT role TO member [WITH ADMIN OPTION]`.
///
/// # Errors
/// [`Error::Unsupported`] when the grant would close a membership cycle; a missing role, or
/// `40001`, as [`claim_membership_sides`] reports.
pub(super) fn run_grant_role(
    plan: &GrantRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    claim_membership_sides(engine, txn, &plan.roles, &plan.members)?;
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
                // Keep the membership, drop only the right to pass it on: a rewrite of the edge,
                // so it holds its two sides as a grant does.
                claim_membership_sides(
                    engine,
                    txn,
                    std::slice::from_ref(role),
                    std::slice::from_ref(member),
                )?;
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
/// The name is held exclusive for the rest of the transaction (see [`rbac::claim_role_names`]),
/// and any membership row still naming it, on either side, and any grant still held under it, on
/// an object or a column, are removed before the role is made: a new role starts with no members,
/// in no role but those `IN ROLE` names, and with no privilege of its own.
///
/// # Errors
/// [`Error::Unsupported`] when the role already exists and `IF NOT EXISTS` was not given; a missing
/// `IN ROLE` role, or `40001`, as [`claim_membership_sides`] reports.
pub(super) fn run_create_role(
    plan: &CreateRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    rbac::claim_role_names(
        engine,
        txn,
        std::iter::once(plan.name.as_str()),
        RowLockMode::Exclusive,
    )?;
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
    rbac::delete_memberships_of(engine, txn, &plan.name)?;
    rbac::delete_grants_naming_role(engine, txn, &plan.name, false)?;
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
    claim_membership_sides(engine, txn, &plan.in_role, std::slice::from_ref(&plan.name))?;
    for role in &plan.in_role {
        rbac::insert_membership(engine, txn, role, &plan.name, false)?;
    }
    Ok(ExecutionResult::RoleCreated)
}

/// `DROP ROLE | USER`.
///
/// A role that still owns objects is refused: dropping it would leave those objects owned by a
/// name nothing can resolve, and the safe reading of an unresolvable owner (superuser-only) would
/// silently lock everyone else out of data they could reach a moment earlier. So is a role
/// recorded as the owner of a database, and a role that holds or granted a privilege, on a table,
/// a column, a schema, a sequence, a routine or the database, or that a row-level security policy
/// names (see [`refuse_while_named`]): a role created later under the name would take them over.
/// Its memberships, on either side, go with it.
///
/// Each name is held exclusive for the rest of the transaction (see [`rbac::claim_role_names`])
/// before anything is read, and everything is then read as last committed: a statement in another
/// open transaction that creates or renames a role of the name, adds a membership, grants a
/// privilege to it, gives it an object or a database, or names it in a policy is refused with
/// `40001`, whichever comes second, and one that committed before is seen.
///
/// # Errors
/// `42704` when a named role does not exist (without `IF EXISTS`); `2BP01` while it owns objects
/// or a database, holds or granted privileges, or a policy names it; `40001` while another
/// transaction holds one of the names; storage errors.
pub(super) fn run_drop_role(
    plan: &DropRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    rbac::claim_role_names(
        engine,
        txn,
        plan.names.iter().map(String::as_str),
        RowLockMode::Exclusive,
    )?;
    let _latest = rbac::LatestReads::begin(engine, txn)?;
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
        if let Some(database) = rbac::database_owned_by(name) {
            return Err(Error::DependentObjects(format!(
                "cannot drop role `{name}`: it owns database `{database}`; give the database to \
                 another role with ALTER DATABASE ... OWNER TO first"
            )));
        }
        if let Some(object) = first_object_owned_by(engine, txn, name)? {
            return Err(Error::DependentObjects(format!(
                "cannot drop role `{name}`: it still owns `{object}`; reassign or drop the \
                 objects it owns first"
            )));
        }
        refuse_while_named(engine, txn, name)?;
        rbac::delete_memberships_of(engine, txn, name)?;
        rbac::delete_role_row(engine, txn, name)?;
    }
    Ok(ExecutionResult::RoleDropped)
}

/// How many of the objects that keep a role from being dropped its refusal names; the rest are
/// counted.
const LISTED_DEPENDENTS: usize = 100;

/// The rows on objects that exist which name a role, as the entries a refusal lists, and the
/// policies naming it on tables that are gone.
#[derive(Default)]
struct NamedBy {
    /// The objects it owns (filled only by a check that asks for them).
    owned: std::collections::BTreeSet<String>,
    /// The objects on which it holds or granted a privilege.
    privileges: std::collections::BTreeSet<String>,
    /// The columns on which it holds or granted a privilege.
    column_privileges: std::collections::BTreeSet<String>,
    /// The policies whose role list can be read as naming it.
    policies: std::collections::BTreeSet<String>,
    /// The policies naming it on tables that are gone.
    gone: Vec<(String, String, String)>,
}

impl NamedBy {
    /// Read every privilege row naming `name`, as its holder or as the role that granted it, and
    /// every row-level security policy whose role list can be read as naming it.
    fn read(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<Self, Error> {
        let mut named = Self::default();
        let (objects, columns) = rbac::grants_naming_role(engine, txn, name)?;
        for (kind, object) in objects {
            if let Some(kind) = kind
                && object_exists(engine, txn, kind, &object)?
            {
                named
                    .privileges
                    .insert(format!("privileges for {} `{object}`", kind.noun()));
            }
        }
        for (object, column) in columns {
            let (schema, table) = super::ownership::relation_of(&object);
            if engine
                .lookup_table_as_of_in(txn, schema, table)?
                .is_some_and(|t| t.columns.iter().any(|c| c.name == column))
            {
                named.column_privileges.insert(format!(
                    "privileges for column `{column}` of table `{object}`"
                ));
            }
        }
        for (schema, table, policy) in super::policies_naming_role(engine, txn, name)? {
            if engine
                .lookup_table_as_of_in(txn, &schema, &table)?
                .is_some()
            {
                named.policies.insert(format!(
                    "target of policy `{policy}` on table `{schema}.{table}`"
                ));
            } else {
                named.gone.push((schema, table, policy));
            }
        }
        Ok(named)
    }

    /// Also read the objects that exist and whose owner is recorded as `name`.
    fn read_owned(
        &mut self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        name: &str,
    ) -> Result<(), Error> {
        for (kind, object) in rbac::objects_owned_by(engine, txn, name)? {
            if object_exists(engine, txn, kind, &object)? {
                self.owned
                    .insert(format!("owner of {} `{object}`", kind.noun()));
            }
        }
        Ok(())
    }

    /// When nothing that exists names `name`, remove the rows of the kinds read that are left on
    /// objects already gone: nothing could revoke them, and a role that takes the name must not
    /// take them over. Reports whether nothing names it.
    fn clear_if_unnamed(
        self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        name: &str,
    ) -> Result<Result<(), Self>, Error> {
        if !(self.owned.is_empty()
            && self.privileges.is_empty()
            && self.column_privileges.is_empty()
            && self.policies.is_empty())
        {
            return Ok(Err(self));
        }
        rbac::delete_grants_naming_role(engine, txn, name, true)?;
        for (schema, table, policy) in self.gone {
            super::delete_policy_row(engine, txn, &schema, &table, &policy)?;
        }
        Ok(Ok(()))
    }

    /// The entries of a refusal, the first [`LISTED_DEPENDENTS`] of them, then how many more, and
    /// the advice on clearing what they name.
    fn listed(self) -> (String, String) {
        let privileges = !(self.privileges.is_empty() && self.column_privileges.is_empty());
        let policies = !self.policies.is_empty();
        // The advice names only the kinds of rows there are.
        let steps: Vec<&str> = [
            (
                !self.owned.is_empty(),
                "give these objects to another role with ALTER ... OWNER TO",
            ),
            (privileges, "revoke these privileges"),
            (
                policies,
                "take the role out of these policies with ALTER POLICY ... TO",
            ),
        ]
        .into_iter()
        .filter_map(|(present, step)| present.then_some(step))
        .collect();
        let advice = match steps.as_slice() {
            [] => String::new(),
            [only] => format!("{only} first"),
            [first @ .., last] => format!("{} and {last} first", first.join(", ")),
        };
        let dependents: Vec<String> = self
            .owned
            .into_iter()
            .chain(self.privileges)
            .chain(self.column_privileges)
            .chain(self.policies)
            .collect();
        let mut list = dependents
            .iter()
            .take(LISTED_DEPENDENTS)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(more) = dependents.len().checked_sub(LISTED_DEPENDENTS)
            && more > 0
        {
            let plural = if more == 1 { "" } else { "s" };
            list = format!("{list}, and {more} other object{plural}");
        }
        (list, advice)
    }
}

/// Refuse (`2BP01`) to drop the role `name` while a privilege on an object that exists names it,
/// as its holder or as the role that granted it, or while a row-level security policy on a table
/// that exists can be read as naming it in its role list. The message names each such object, the
/// first [`LISTED_DEPENDENTS`] of them, and counts the rest.
///
/// Rows of the same kinds left on objects that are gone are removed instead: nothing could revoke
/// them, and a role created later under the name must not take them over.
fn refuse_while_named(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<(), Error> {
    let Err(named) = NamedBy::read(engine, txn, name)?.clear_if_unnamed(engine, txn, name)? else {
        return Ok(());
    };
    let (list, advice) = named.listed();
    Err(Error::DependentObjects(format!(
        "cannot drop role `{name}` because objects depend on it: {list}; {advice}"
    )))
}

/// Refuse (`2BP01`) to rename the role `old` to `new` while a row on an object that exists names
/// `new` as a role: its owner, the grantor of a privilege, or an entry a policy's role list can be
/// read as. A login with no role of its own owns what it creates and grants under its login name,
/// and the role renamed to that name would take all of it over. The message names each such
/// object, the first [`LISTED_DEPENDENTS`] of them, and counts the rest. Grants still held under
/// `new` are removed by the caller before.
///
/// Rows of these kinds left on objects that are gone are removed instead, as `DROP ROLE` removes
/// them.
fn refuse_recorded_under(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let mut named = NamedBy::read(engine, txn, new)?;
    named.read_owned(engine, txn, new)?;
    let Err(named) = named.clear_if_unnamed(engine, txn, new)? else {
        return Ok(());
    };
    let (list, advice) = named.listed();
    Err(Error::DependentObjects(format!(
        "cannot rename role `{old}` to `{new}` because objects are recorded under that name: \
         {list}; {advice} (the deployment guide lists the rows that name a role)"
    )))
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
        ObjectKind::Schema => schema_exists(object, engine)?,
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

/// `ALTER ROLE | USER old RENAME TO new`.
///
/// Roles are known by name, so every catalog row naming `old` names `new` afterwards: the role row,
/// memberships on both sides, grants held and grants made (on tables, columns, schemas, sequences,
/// routines, types and databases), ownership of every kind of object, and the role lists of
/// row-level security policies. Membership rows still naming `new` are removed first, as `CREATE
/// ROLE` removes them, and so are grants still held under `new`, so the renamed role takes none
/// it was not given under its old name. Any other row naming `new` as a role on an object that
/// exists (its owner, the grantor of a privilege, a policy's role list) refuses the rename, also
/// for a superuser (see [`refuse_recorded_under`]): a login with no role of its own owns and
/// grants under its login name, and the renamed role would take that over.
///
/// Only a superuser, or a role with `CREATEROLE` that holds the admin option on the role, renames
/// it, and only a superuser renames a superuser role or a role that belongs to one.
///
/// Both names are held exclusive for the rest of the transaction (see [`rbac::claim_role_names`])
/// before anything is read, so a statement in another open transaction that creates or drops a
/// role of either name, adds a membership, grants a privilege or gives an object to either name is
/// refused with `40001`, whichever comes second. Who may rename, and whether the names exist, are
/// then read as last committed, and so is every row that is moved.
///
/// The owner of a database is recorded by name for the whole server, outside this database's
/// catalog, and a rename here does not move it: a role recorded as the owner of a database cannot
/// be renamed, and no role may be renamed to such a name (`2BP01`), until the database is given to
/// another role.
///
/// A session keeps the name it logged in or switched to: one acting as `old` acts as a role that
/// no longer exists, with what `PUBLIC` holds, until it switches or reconnects. That is why the
/// session's own login and current role cannot be renamed, and a role that prepared transactions
/// still waiting to be finished cannot either: they are finished by the name that prepared them.
///
/// # Errors
/// `0A000` for the session user or the current user, `42501` when the session may not administer
/// the role, `40001` while another transaction holds either name, `42704` when it does not exist,
/// `42710` when the new name is taken (or is the old one), `2BP01` when either name is recorded as
/// the owner of a database or a row on an object names the new name, `55006` while transactions
/// prepared as either name wait; storage errors.
pub(super) fn run_rename_role(
    plan: &RenameRolePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let (old, new) = (plan.name.as_str(), plan.new_name.as_str());
    let in_use = |who: &str| Error::Coded {
        message: format!("the {who} cannot be renamed"),
        sqlstate: "0A000",
    };
    if old == session_ctx::session_user() {
        return Err(in_use("session user"));
    }
    let actor = actor();
    if old == actor {
        return Err(in_use("current user"));
    }
    // Asked before the names are held, so a session that may not rename the role neither holds
    // them nor learns that another transaction does, and again once they are held.
    may_rename_role(engine, txn, &actor, old)?;
    rbac::claim_role_names(engine, txn, [old, new], RowLockMode::Exclusive)?;
    may_rename_role(engine, txn, &actor, old)?;
    if !rbac::role_exists(engine, txn, old)? {
        return Err(Error::ObjectNotFound(format!(
            "role `{old}` does not exist"
        )));
    }
    if old == new || rbac::role_exists(engine, txn, new)? {
        return Err(Error::ObjectExists(format!("role `{new}` already exists")));
    }
    if let Some(database) = rbac::database_owned_by(old) {
        return Err(Error::DependentObjects(format!(
            "cannot rename role `{old}`: it owns database `{database}`; give the database to \
             another role with ALTER DATABASE ... OWNER TO first"
        )));
    }
    if let Some(database) = rbac::database_owned_by(new) {
        return Err(Error::DependentObjects(format!(
            "cannot rename role `{old}` to `{new}`: database `{database}` is owned by a role of \
             that name; give the database to another role with ALTER DATABASE ... OWNER TO first"
        )));
    }
    let prepared = engine.list_prepared()?;
    if prepared.iter().any(|p| p.owner == old) {
        return Err(Error::Coded {
            message: format!(
                "role `{old}` has prepared transactions waiting for COMMIT PREPARED or ROLLBACK \
                 PREPARED; finish them before renaming it"
            ),
            sqlstate: "55006",
        });
    }
    if prepared.iter().any(|p| p.owner == new) {
        return Err(Error::Coded {
            message: format!(
                "transactions prepared as `{new}` wait for COMMIT PREPARED or ROLLBACK PREPARED; \
                 finish them before a role takes that name"
            ),
            sqlstate: "55006",
        });
    }
    // Every row is read and moved as last committed, the policies' role lists too.
    let _latest = rbac::LatestReads::begin(engine, txn)?;
    rbac::delete_memberships_of(engine, txn, new)?;
    rbac::delete_grants_naming_role(engine, txn, new, false)?;
    refuse_recorded_under(engine, txn, old, new)?;
    rbac::rename_role(engine, txn, old, new)?;
    super::rename_role_in_policies(engine, txn, old, new)?;
    // The routines and triggers that noted the role as the owner of a schema they read still read
    // it while the role owns it, under its new name.
    super::function::rename_owner_in_records(engine, txn, old, new)?;
    super::procedure::rename_owner_in_records(engine, txn, old, new)?;
    super::trigger::rename_owner_in_records(engine, txn, old, new)?;
    crate::notice::notice(format!(
        "a session that logs in as \"{old}\" no longer acts as this role, and a server that \
         authenticates its users lets \"{new}\" log in only once it is given credentials for \
         that name"
    ));
    Ok(ExecutionResult::RoleAltered)
}

/// Refuse (`42501`) a rename of `role` by `actor` unless [`rbac::may_rename_role`]: a superuser
/// may rename any role; another session needs `CREATEROLE` and the admin option on it, and never
/// renames a superuser role or a role that belongs to one.
fn may_rename_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    actor: &str,
    role: &str,
) -> Result<(), Error> {
    if rbac::may_rename_role(engine, txn, actor, role)? {
        return Ok(());
    }
    if rbac::may_create_role(engine, txn, actor)?
        && !rbac::may_administer_role(engine, txn, actor, role)?
    {
        return Err(Error::PermissionDenied(format!(
            "only a superuser may rename role `{role}`: it is a superuser role or belongs to one"
        )));
    }
    Err(Error::PermissionDenied(format!(
        "cannot rename role `{role}`: renaming a role needs a superuser, or a role with \
         CREATEROLE that holds the admin option on it"
    )))
}

/// `SET ROLE` / `RESET ROLE`.
///
/// The membership check is made here, against the memberships as last committed, and not merely in
/// the analyzer: a cached plan must not be able to carry an authorization decision made when the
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
            "cannot SET ROLE to `{role}`; the session is not a member of it"
        )));
    }
    Ok(ExecutionResult::RoleSet(Some(role.clone())))
}

#[cfg(test)]
mod tests {
    use super::NamedBy;

    fn named(owned: &[&str], privileges: &[&str], policies: &[&str]) -> NamedBy {
        let set = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect();
        NamedBy {
            owned: set(owned),
            privileges: set(privileges),
            column_privileges: set(&[]),
            policies: set(policies),
            gone: Vec::new(),
        }
    }

    #[test]
    fn the_advice_names_only_the_kinds_of_rows_listed() {
        let advice = |n: NamedBy| n.listed().1;
        assert_eq!(
            advice(named(&["t"], &["u"], &[])),
            "give these objects to another role with ALTER ... OWNER TO and revoke these \
             privileges first"
        );
        assert_eq!(
            advice(named(&["t"], &[], &["p"])),
            "give these objects to another role with ALTER ... OWNER TO and take the role out of \
             these policies with ALTER POLICY ... TO first"
        );
        assert_eq!(
            advice(named(&[], &["u"], &[])),
            "revoke these privileges first"
        );
        assert_eq!(
            advice(named(&["t"], &["u"], &["p"])),
            "give these objects to another role with ALTER ... OWNER TO, revoke these privileges \
             and take the role out of these policies with ALTER POLICY ... TO first"
        );
        assert!(!advice(named(&["t"], &["u"], &[])).contains("polic"));
    }
}
