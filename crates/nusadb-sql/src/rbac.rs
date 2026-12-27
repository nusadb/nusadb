//! Role-based access control: the role catalog, privilege grants, ownership, and the decision
//! procedure that turns them into a yes or no.
//!
//! # Where the answer comes from
//!
//! A session asks one question — *may `user` do `privilege` to `object`?* — and three things can
//! answer yes:
//!
//! 1. the session is a **superuser**, which bypasses every check;
//! 2. the session **owns** the object, which confers every privilege on it implicitly; or
//! 3. a **grant** exists for the privilege, held by any role the session effectively has —
//!    itself, `PUBLIC`, or any role it inherits membership in, transitively.
//!
//! One grant to `PUBLIC` exists without a catalog row: `CREATE` on the `public` schema, which holds
//! until it is revoked (see [`is_builtin_public_grant`]).
//!
//! Nothing else grants. Absence of a grant is a denial, so a corrupt or unreadable catalog row
//! narrows access rather than widening it: every read path below skips rows it cannot decode
//! instead of guessing at their meaning.
//!
//! # Storage
//!
//! Catalog tables, created lazily on first write, following the same all-text shape as the
//! row-level-security catalogs. No `StorageEngine` treaty change: everything here is ordinary rows
//! in ordinary tables, which also means grants are transactional and crash-safe for free —
//! a `GRANT` inside a rolled-back transaction never took effect.
//!
//! | Table | Columns |
//! |---|---|
//! | [`ROLE_CATALOG`] | `name`, `superuser`, `login`, `createdb`, `createrole`, `inherit` |
//! | [`ROLE_MEMBER_CATALOG`] | `role`, `member`, `admin` |
//! | [`PRIVILEGE_CATALOG`] | `grantee`, `kind`, `object`, `privilege`, `grantor`, `grantable` |
//! | [`OWNER_CATALOG`] | `kind`, `object`, `owner` |
//! | [`REVOKED_DEFAULT_CATALOG`] | `kind`, `object`, `privilege` |
//!
//! # Objects that predate this catalog
//!
//! A table created before access control existed has no owner row. Rather than treat "no owner"
//! as "anyone may", [`object_owner`] reports the bootstrap superuser, so such objects are
//! reachable only by a superuser or an explicit grant. That is the safe reading, and it is why
//! upgrading an installation that used a non-superuser login is a breaking change — documented,
//! deliberate, and preferable to leaving the data open.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nusadb_core::TxnId;
use nusadb_core::engine::{ColumnDef, ColumnType, StorageEngine, TableDef};

use crate::ast::{self, Grantee, ObjectKind, PUBLIC_GRANTEE, Privilege};
use crate::error::Error;
use crate::executor::row;

/// Roles and their attributes.
pub const ROLE_CATALOG: &str = "nusadb_roles";
/// Role membership edges (`member` is a member of `role`).
pub const ROLE_MEMBER_CATALOG: &str = "nusadb_role_members";
/// Object privilege grants.
pub const PRIVILEGE_CATALOG: &str = "nusadb_privileges";
/// Column-scoped privilege grants (`GRANT SELECT (col) ...`). Kept separate from
/// [`PRIVILEGE_CATALOG`] so the table-wide grant format is unchanged.
pub const COLUMN_PRIVILEGE_CATALOG: &str = "nusadb_column_privileges";
/// Object ownership.
pub const OWNER_CATALOG: &str = "nusadb_owners";
/// Built-in `PUBLIC` grants that have been revoked. See [`is_builtin_public_grant`].
pub const REVOKED_DEFAULT_CATALOG: &str = "nusadb_revoked_defaults";
/// The sequences that existed, with no recorded owner, when this build first opened the database.
/// See [`is_legacy_sequence`].
pub const LEGACY_SEQUENCE_CATALOG: &str = "nusadb_legacy_sequences";
/// The row of [`LEGACY_SEQUENCE_CATALOG`] that says the record is complete.
const LEGACY_SEQUENCE_MARKER: &str = "\u{0}snapshot";
/// The index over [`LEGACY_SEQUENCE_CATALOG`]'s name, so a privilege check reads the rows of one
/// sequence instead of the whole list.
const LEGACY_SEQUENCE_INDEX: &str = "nusadb_legacy_sequences_name";
/// `(name)`.
const LEGACY_SEQUENCE_SCHEMA: [ColumnType; 1] = [ColumnType::Text];

/// `(name, superuser, login, createdb, createrole, inherit)`.
const ROLE_SCHEMA: [ColumnType; 6] = [
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
];
/// `(role, member, admin)`.
const MEMBER_SCHEMA: [ColumnType; 3] = [ColumnType::Text, ColumnType::Text, ColumnType::Text];
/// `(grantee, kind, object, privilege, grantor, grantable)`.
const PRIVILEGE_SCHEMA: [ColumnType; 6] = [
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
];
/// `(grantee, object, column, privilege, grantor, grantable)` — object is always a table.
const COLUMN_PRIVILEGE_SCHEMA: [ColumnType; 6] = [
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
];
/// `(kind, object, owner)`.
const OWNER_SCHEMA: [ColumnType; 3] = [ColumnType::Text, ColumnType::Text, ColumnType::Text];
/// `(kind, object, privilege)`.
const REVOKED_DEFAULT_SCHEMA: [ColumnType; 3] =
    [ColumnType::Text, ColumnType::Text, ColumnType::Text];

/// The boolean spelling used in the all-text catalogs.
const TRUE: &str = "t";
/// See [`TRUE`]. Any value that is not [`TRUE`] reads as false, so an unreadable flag denies.
const FALSE: &str = "f";

/// Whether the stored bytes of a catalog row may hold the text `needle`. A text value is stored as
/// its own bytes, so a row without them cannot name it, and a lookup of one object skips decoding
/// the rows of every other.
pub(crate) fn may_name(bytes: &[u8], needle: &str) -> bool {
    let Some((&first, rest)) = needle.as_bytes().split_first() else {
        return true;
    };
    // Only the places that hold the first byte are compared.
    let mut from = 0;
    while let Some(found) = bytes
        .get(from..)
        .and_then(|tail| tail.iter().position(|&b| b == first))
    {
        let at = from + found + 1;
        if bytes.get(at..at + rest.len()) == Some(rest) {
            return true;
        }
        from = at;
    }
    false
}

/// Render a flag for storage.
fn flag(value: bool) -> String {
    if value { TRUE } else { FALSE }.to_owned()
}

/// A role as stored, with its attributes resolved.
///
/// The attributes are independent switches rather than a level or a bitmask, which is what the SQL
/// standard models and what `ALTER ROLE r NOCREATEDB` expects to change on its own; grouping them
/// into a flags type would only rename the same five booleans.
#[allow(
    clippy::struct_excessive_bools,
    reason = "each attribute is an independent role switch the SQL surface sets by name"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRecord {
    /// Role name.
    pub name: String,
    /// Bypasses every privilege check.
    pub superuser: bool,
    /// May open a connection.
    pub login: bool,
    /// May create databases.
    pub create_db: bool,
    /// May create, alter, and drop roles.
    pub create_role: bool,
    /// Whether membership automatically confers the granted role's privileges.
    pub inherit: bool,
}

/// A grant as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRecord {
    /// Who holds it.
    pub grantee: Grantee,
    /// What kind of object.
    pub kind: ObjectKind,
    /// The object's canonical name.
    pub object: String,
    /// The privilege held.
    pub privilege: Privilege,
    /// The role that granted it — the audit trail `REVOKE ... CASCADE` walks.
    pub grantor: String,
    /// Whether the holder may pass it on.
    pub grantable: bool,
}

/// A column-scoped grant as stored. The object is always a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnGrantRecord {
    /// Who holds it.
    pub grantee: Grantee,
    /// The table's canonical (`schema.table`) name.
    pub object: String,
    /// The column the privilege is scoped to.
    pub column: String,
    /// The privilege held on that column (`SELECT`, `INSERT`, `UPDATE`, or `REFERENCES`).
    pub privilege: Privilege,
    /// The role that granted it.
    pub grantor: String,
    /// Whether the holder may pass it on.
    pub grantable: bool,
}

/// Whether `name` is usable as a role name.
///
/// The reserved grantee spelling `public` is refused so a real role can never collide with the
/// pseudo-role every session belongs to — otherwise `GRANT ... TO public` would be ambiguous
/// between "everyone" and "that one role", and the ambiguity would resolve toward more access.
///
/// # Errors
/// Returns [`Error::Unsupported`] for an empty or reserved name.
pub fn validate_role_name(name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::InvalidStatement(
            "a role name may not be empty".to_owned(),
        ));
    }
    if name.eq_ignore_ascii_case(PUBLIC_GRANTEE) {
        return Err(Error::InvalidStatement(
            "`public` is reserved for the pseudo-role every session belongs to and may not be \
             created, altered, or dropped as a role"
                .to_owned(),
        ));
    }
    // The bootstrap superuser's name is what `object_owner` reports for every unowned object, so
    // a catalog role created under that name would inherit ownership of them all. Reserve it.
    if name.eq_ignore_ascii_case(crate::BOOTSTRAP_SUPERUSER) {
        return Err(Error::InvalidStatement(format!(
            "`{}` is reserved for the bootstrap superuser and may not be created, altered, or \
             dropped as a role",
            crate::BOOTSTRAP_SUPERUSER
        )));
    }
    Ok(())
}

/// Whether `name` may be given to a role being created or renamed, or written into the role list
/// of a row-level security policy: [`validate_role_name`], and no comma.
///
/// A policy keeps its role list as one text with the names joined by commas, so a comma inside a
/// name would make the list read as other names.
///
/// # Errors
/// What [`validate_role_name`] refuses; `42602` for a name that holds a comma.
pub fn validate_new_role_name(name: &str) -> Result<(), Error> {
    validate_role_name(name)?;
    refuse_comma_in_role_name(name)
}

/// Refuse (`42602`) a role name that holds a comma (see [`validate_new_role_name`]).
///
/// # Errors
/// `42602` for a name that holds a comma.
pub fn refuse_comma_in_role_name(name: &str) -> Result<(), Error> {
    if name.contains(',') {
        return Err(Error::Coded {
            message: format!("invalid role name \"{name}\": a role name may not contain a comma"),
            sqlstate: "42602",
        });
    }
    Ok(())
}

/// Whether the role list `listed` of a row-level security policy can be read as naming `name`.
///
/// It can when `name`, split at its commas as the list was, is a run of its entries. So a role an
/// earlier release created with a comma in its name is named by a list that holds it whole.
#[must_use]
pub fn role_list_may_name(listed: &[String], name: &str) -> bool {
    let wanted: Vec<&str> = name.split(',').collect();
    listed
        .windows(wanted.len())
        .any(|run| run.iter().zip(&wanted).all(|(entry, part)| entry == part))
}

/// Whether the role list `listed` of a row-level security policy can be read in more than one way.
///
/// It can when a role of `roles` whose name holds a comma (one an earlier release created) can be
/// read in it: the entries around that comma could name that role or two others.
#[must_use]
pub fn role_list_is_ambiguous<'a>(
    listed: &[String],
    roles: impl IntoIterator<Item = &'a str>,
) -> bool {
    listed.len() > 1
        && roles
            .into_iter()
            .any(|role| role.contains(',') && role_list_may_name(listed, role))
}

// === Catalog creation =====================================================

/// Look up a catalog table, creating it with `columns` if absent.
fn ensure_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    columns: &[&str],
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, name)? {
        return Ok(schema.id);
    }
    let def = TableDef {
        schema: "public".to_owned(),
        name: name.to_owned(),
        columns: columns
            .iter()
            .map(|c| ColumnDef {
                name: (*c).to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            })
            .collect(),
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Create the role catalog if absent.
fn ensure_role_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    ensure_catalog(
        engine,
        txn,
        ROLE_CATALOG,
        &[
            "name",
            "superuser",
            "login",
            "createdb",
            "createrole",
            "inherit",
        ],
    )
}

/// Create the membership catalog if absent.
fn ensure_member_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    ensure_catalog(
        engine,
        txn,
        ROLE_MEMBER_CATALOG,
        &["role", "member", "admin"],
    )
}

/// Create the privilege catalog if absent.
fn ensure_privilege_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    ensure_catalog(
        engine,
        txn,
        PRIVILEGE_CATALOG,
        &[
            "grantee",
            "kind",
            "object",
            "privilege",
            "grantor",
            "grantable",
        ],
    )
}

/// Create the ownership catalog if absent.
fn ensure_owner_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    ensure_catalog(engine, txn, OWNER_CATALOG, &["kind", "object", "owner"])
}

// === Roles ================================================================

/// Every role in the catalog.
///
/// Read as last committed (plus `txn`'s own writes) whatever `txn`'s snapshot: a role's attributes
/// decide what a session may do, so a transaction never decides with an older copy of them.
///
/// # Errors
/// Propagates storage errors. A row that does not decode to the expected shape is skipped.
pub fn all_roles(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<RoleRecord>, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let Some(cat) = engine.lookup_table_as_of(txn, ROLE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &ROLE_SCHEMA)?;
        if let [
            ast::Value::Text(name),
            ast::Value::Text(superuser),
            ast::Value::Text(login),
            ast::Value::Text(create_db),
            ast::Value::Text(create_role),
            ast::Value::Text(inherit),
        ] = row.as_slice()
        {
            out.push(RoleRecord {
                name: name.clone(),
                superuser: superuser == TRUE,
                login: login == TRUE,
                create_db: create_db == TRUE,
                create_role: create_role == TRUE,
                inherit: inherit == TRUE,
            });
        }
    }
    Ok(out)
}

/// Look up one role by name.
///
/// # Errors
/// Propagates storage errors.
pub fn lookup_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<RoleRecord>, Error> {
    Ok(all_roles(engine, txn)?.into_iter().find(|r| r.name == name))
}

/// Insert a role. The caller has already checked that the name is free.
///
/// # Errors
/// Propagates storage errors.
pub fn insert_role(engine: &dyn StorageEngine, txn: TxnId, role: &RoleRecord) -> Result<(), Error> {
    let cat = ensure_role_catalog(engine, txn)?;
    let row = [
        ast::Value::Text(role.name.clone()),
        ast::Value::Text(flag(role.superuser)),
        ast::Value::Text(flag(role.login)),
        ast::Value::Text(flag(role.create_db)),
        ast::Value::Text(flag(role.create_role)),
        ast::Value::Text(flag(role.inherit)),
    ];
    let bytes = row::encode(&row, &ROLE_SCHEMA)?;
    engine.insert(txn, cat, &bytes)?;
    Ok(())
}

/// Replace a role's stored attributes (an `ALTER ROLE` rewrite).
///
/// # Errors
/// Propagates storage errors.
pub fn update_role(engine: &dyn StorageEngine, txn: TxnId, role: &RoleRecord) -> Result<(), Error> {
    delete_role_row(engine, txn, &role.name)?;
    insert_role(engine, txn, role)
}

/// Remove a role's catalog row, reporting whether one was present. The row is found as last
/// committed, as [`all_roles`] reads it.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_role_row(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<bool, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let Some(cat) = engine.lookup_table_as_of(txn, ROLE_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &ROLE_SCHEMA)?;
        if matches!(row.first(), Some(ast::Value::Text(n)) if n == name) {
            victims.push(tid);
        }
    }
    let present = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(present)
}

/// `ALTER ROLE old RENAME TO new` in the role catalogs.
///
/// Every row of the role, membership, privilege, column privilege and owner catalogs that names
/// `old` names `new` instead, read as last committed (plus `txn`'s own writes). The caller has
/// checked that `old` exists and `new` does not.
///
/// # Errors
/// Propagates storage errors.
pub fn rename_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    for (catalog, schema, columns) in [
        (ROLE_CATALOG, &ROLE_SCHEMA[..], &[0][..]),
        (ROLE_MEMBER_CATALOG, &MEMBER_SCHEMA[..], &[0, 1][..]),
        (PRIVILEGE_CATALOG, &PRIVILEGE_SCHEMA[..], &[0, 4][..]),
        (
            COLUMN_PRIVILEGE_CATALOG,
            &COLUMN_PRIVILEGE_SCHEMA[..],
            &[0, 4][..],
        ),
        (OWNER_CATALOG, &OWNER_SCHEMA[..], &[2][..]),
    ] {
        rename_in_catalog(engine, txn, catalog, schema, columns, old, new)?;
    }
    Ok(())
}

/// Rewrite each row of `catalog` whose text in one of `columns` is `old` to hold `new` there.
fn rename_in_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    schema: &[ColumnType],
    columns: &[usize],
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(());
    };
    let mut rewrites = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !may_name(&bytes, old) {
            continue;
        }
        let mut row = row::decode(&bytes, schema)?;
        let mut renamed = false;
        for &column in columns {
            if let Some(ast::Value::Text(name)) = row.get_mut(column)
                && name == old
            {
                new.clone_into(name);
                renamed = true;
            }
        }
        if renamed {
            rewrites.push((tid, row::encode(&row, schema)?));
        }
    }
    drop(scan);
    for (tid, bytes) in rewrites {
        engine.update(txn, cat.id, tid, &bytes)?;
    }
    Ok(())
}

// === Membership ===========================================================

/// One membership edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipRecord {
    /// The role whose privileges flow to `member`.
    pub role: String,
    /// The role receiving them.
    pub member: String,
    /// Whether `member` may grant this membership on.
    pub admin: bool,
}

/// Every membership edge.
///
/// Read as last committed (plus `txn`'s own writes) whatever `txn`'s snapshot, for the same reason
/// as [`all_roles`].
///
/// # Errors
/// Propagates storage errors.
pub fn all_memberships(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<MembershipRecord>, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let Some(cat) = engine.lookup_table_as_of(txn, ROLE_MEMBER_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &MEMBER_SCHEMA)?;
        if let [
            ast::Value::Text(role),
            ast::Value::Text(member),
            ast::Value::Text(admin),
        ] = row.as_slice()
        {
            out.push(MembershipRecord {
                role: role.clone(),
                member: member.clone(),
                admin: admin == TRUE,
            });
        }
    }
    Ok(out)
}

/// Add or update a membership edge. Re-granting an existing membership with `WITH ADMIN OPTION`
/// upgrades it in place rather than duplicating the row.
///
/// # Errors
/// Propagates storage errors.
pub fn insert_membership(
    engine: &dyn StorageEngine,
    txn: TxnId,
    role: &str,
    member: &str,
    admin: bool,
) -> Result<(), Error> {
    delete_membership(engine, txn, role, member)?;
    let cat = ensure_member_catalog(engine, txn)?;
    let row = [
        ast::Value::Text(role.to_owned()),
        ast::Value::Text(member.to_owned()),
        ast::Value::Text(flag(admin)),
    ];
    let bytes = row::encode(&row, &MEMBER_SCHEMA)?;
    engine.insert(txn, cat, &bytes)?;
    Ok(())
}

/// Remove a membership edge, reporting whether one was present. The edge is found as last
/// committed, as [`all_memberships`] reads it.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_membership(
    engine: &dyn StorageEngine,
    txn: TxnId,
    role: &str,
    member: &str,
) -> Result<bool, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let Some(cat) = engine.lookup_table_as_of(txn, ROLE_MEMBER_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &MEMBER_SCHEMA)?;
        if matches!((row.first(), row.get(1)),
            (Some(ast::Value::Text(r)), Some(ast::Value::Text(m))) if r == role && m == member)
        {
            victims.push(tid);
        }
    }
    let present = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(present)
}

/// Remove every membership edge mentioning `name`, on either side — used when a role is dropped so
/// no edge is left pointing at a role that no longer exists.
///
/// The edges are found as last committed, as [`all_memberships`] reads them.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_memberships_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<(), Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let Some(cat) = engine.lookup_table_as_of(txn, ROLE_MEMBER_CATALOG)? else {
        return Ok(());
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &MEMBER_SCHEMA)?;
        if matches!((row.first(), row.get(1)),
            (Some(ast::Value::Text(r)), Some(ast::Value::Text(m))) if r == name || m == name)
        {
            victims.push(tid);
        }
    }
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(())
}

/// The set of roles `user` effectively acts as: itself plus every role it inherits, transitively.
///
/// Only edges whose *member* inherits are followed — a `NOINHERIT` role holds its memberships but
/// must `SET ROLE` to use them, so they do not silently widen what its statements may do.
///
/// The walk is a breadth-first closure with a visited set, so a membership cycle (which
/// [`would_create_cycle`] prevents at grant time, but which a hand-edited catalog could still
/// contain) terminates instead of looping forever.
///
/// # Errors
/// Propagates storage errors.
pub fn effective_roles(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
) -> Result<BTreeSet<String>, Error> {
    let memberships = all_memberships(engine, txn)?;
    let roles = all_roles(engine, txn)?;
    Ok(effective_roles_from(&memberships, &roles, user))
}

/// The membership closure computed from already-fetched catalogs — no scan. Split out so a caller
/// that also needs `all_roles`/`all_memberships` for something else (the superuser attribute, a
/// grant scan) fetches each catalog once instead of paying for a fresh scan per question.
fn effective_roles_from(
    memberships: &[MembershipRecord],
    roles: &[RoleRecord],
    user: &str,
) -> BTreeSet<String> {
    effective_roles_in_order(memberships, roles, user)
        .into_iter()
        .collect()
}

/// [`effective_roles_from`] as a list, nearest first: `user` itself, then the roles it is a direct
/// member of, then theirs, breadth first. The order in which a grant option is looked for among
/// them (see [`ResolvedSession::grantor_for`]).
fn effective_roles_in_order(
    memberships: &[MembershipRecord],
    roles: &[RoleRecord],
    user: &str,
) -> Vec<String> {
    let inherits: HashMap<&str, bool> =
        roles.iter().map(|r| (r.name.as_str(), r.inherit)).collect();

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    seen.insert(user);
    let mut order = vec![user.to_owned()];
    let mut next = 0;
    while let Some(current) = order.get(next).cloned() {
        next += 1;
        // A role absent from the catalog (the bootstrap superuser, which is not a stored role)
        // inherits by default — the standard behaviour, and the conservative one only because the
        // bootstrap user bypasses checks anyway.
        if !inherits.get(current.as_str()).copied().unwrap_or(true) {
            continue;
        }
        for edge in memberships.iter().filter(|e| e.member == current) {
            if seen.insert(edge.role.as_str()) {
                order.push(edge.role.clone());
            }
        }
    }
    order
}

/// The full membership closure of `user`: every role it is a member of, directly or transitively,
/// **ignoring the `INHERIT` flag**. This is the set a session may `SET ROLE` into — a `NOINHERIT`
/// role does not automatically wield its memberships' privileges (that is [`effective_roles_from`],
/// which stops at the `NOINHERIT` edge), but it may still switch into them, which is precisely what
/// `NOINHERIT` is for. `user` itself is included (a session may always `SET ROLE` back to itself).
fn membership_closure_from(memberships: &[MembershipRecord], user: &str) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    seen.insert(user.to_owned());
    let mut frontier = vec![user.to_owned()];
    while let Some(current) = frontier.pop() {
        for edge in memberships.iter().filter(|e| e.member == current) {
            if seen.insert(edge.role.clone()) {
                frontier.push(edge.role.clone());
            }
        }
    }
    seen
}

/// Whether the role `user` is a superuser, or a member of one, read in a short transaction of its
/// own.
///
/// # Errors
/// Propagates storage errors.
pub fn is_superuser_now(engine: &dyn StorageEngine, user: &str) -> Result<bool, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::ReadCommitted)?;
    let resolved = ResolvedSession::resolve(engine, txn, user);
    let _ = crate::executor::deferred::rollback(engine, txn);
    Ok(resolved?.is_superuser())
}

/// The membership closure a session effectively holds, and whether it is a superuser.
///
/// Both facts come from the same two catalogs (roles and memberships), so resolving them together
/// in one scan pass avoids the scan-and-throw-away that separate [`effective_roles`] +
/// [`principal`] calls paid.
pub fn resolve_session(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
) -> Result<(BTreeSet<String>, bool), Error> {
    let resolved = ResolvedSession::resolve(engine, txn, user)?;
    Ok((resolved.effective, resolved.superuser))
}

/// What one session may do to the columns of one table with one privilege, decided from one read
/// of the owner and grant catalogs.
#[derive(Debug)]
struct ColumnAccess {
    /// Ownership or a table-wide grant, which covers every column.
    table_wide: bool,
    /// The columns a column-scoped grant covers.
    columns: HashSet<String>,
}

impl ColumnAccess {
    /// Whether the session may access `column`.
    fn covers(&self, column: &str) -> bool {
        self.table_wide || self.columns.contains(column)
    }
}

/// What a session has read of the access catalogs, per transaction.
#[derive(Debug, Default)]
struct AccessReads {
    /// The column decisions, per table and privilege.
    columns: HashMap<(TxnId, String, Privilege), ColumnAccess>,
    /// The grants on each object asked about.
    grants: HashMap<(TxnId, ObjectKind, String), Arc<[GrantRecord]>>,
    /// The recorded owners of the objects asked about.
    owners: HashMap<(TxnId, ObjectKind, String), Option<String>>,
    /// Every column grant, once read.
    column_grants: Option<(TxnId, Arc<[ColumnGrantRecord]>)>,
}

/// The sessions of the view owners a statement's analysis reads relations as (see
/// [`crate::analyzer::view_role`]), each resolved once per statement, as the statement's own is.
#[derive(Debug, Default)]
pub struct ViewRoleSessions(std::cell::RefCell<Vec<(String, ResolvedSession)>>);

impl ViewRoleSessions {
    /// The session of `role`, resolved on first use.
    ///
    /// # Errors
    /// Propagates catalog storage errors.
    pub fn session(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        role: &str,
    ) -> Result<ResolvedSession, Error> {
        if let Some((_, session)) = self.0.borrow().iter().find(|(name, _)| name == role) {
            return Ok(session.clone());
        }
        let session = ResolvedSession::resolve(engine, txn, role)?;
        self.0.borrow_mut().push((role.to_owned(), session.clone()));
        Ok(session)
    }
}

/// A session resolved to the roles it effectively holds and whether it is a superuser — the two
/// facts every privilege question turns on, computed once from the role and membership catalogs.
///
/// Every RBAC question in one statement is about the same session, so resolving it once and asking
/// the resolved session (rather than re-deriving it per question) is what keeps a statement that
/// touches several tables from re-scanning the role catalogs per table. The decision procedure
/// lives here as pure methods over already-fetched catalog rows; the free functions below fetch
/// those rows and delegate, so a caller with nothing cached gets the exact same answer.
#[derive(Debug, Clone)]
pub struct ResolvedSession {
    /// Every role the session effectively holds — itself and everything it inherits, transitively.
    /// Used for privilege and ownership decisions.
    effective: BTreeSet<String>,
    /// The same roles nearest first (see [`effective_roles_in_order`]).
    nearest_first: Vec<String>,
    /// Every role the session may `SET ROLE` into — the full membership closure, ignoring
    /// `INHERIT`. A superset of `effective` (a `NOINHERIT` edge is in `assumable` but not
    /// `effective`).
    assumable: BTreeSet<String>,
    /// Whether any of the effective roles carries the superuser attribute.
    superuser: bool,
    /// What has been read of the access catalogs so far, shared with this session's clones. A
    /// statement that checks every column of a table, the same columns again under each partition
    /// of a parent, or several privileges on one table then reads the catalogs once rather than
    /// once per check. As with the roles above, a holder keeps a session for one statement, so a
    /// grant or revoke reaches the next statement.
    reads: Arc<Mutex<AccessReads>>,
}

impl ResolvedSession {
    /// Resolve `user` against the role and membership catalogs (one scan of each).
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn resolve(engine: &dyn StorageEngine, txn: TxnId, user: &str) -> Result<Self, Error> {
        if user == crate::BOOTSTRAP_SUPERUSER {
            let mut effective = BTreeSet::new();
            effective.insert(user.to_owned());
            return Ok(Self {
                assumable: effective.clone(),
                effective,
                nearest_first: vec![user.to_owned()],
                superuser: true,
                reads: Arc::default(),
            });
        }
        let (memberships, roles) = {
            let _latest = LatestReads::begin(engine, txn)?;
            (all_memberships(engine, txn)?, all_roles(engine, txn)?)
        };
        let nearest_first = effective_roles_in_order(&memberships, &roles, user);
        let effective: BTreeSet<String> = nearest_first.iter().cloned().collect();
        let assumable = membership_closure_from(&memberships, user);
        let superuser = roles
            .iter()
            .any(|r| r.superuser && effective.contains(&r.name));
        Ok(Self {
            effective,
            nearest_first,
            assumable,
            superuser,
            reads: Arc::default(),
        })
    }

    /// Whether the session is a superuser (bypasses every check).
    #[must_use]
    pub const fn is_superuser(&self) -> bool {
        self.superuser
    }

    /// The roles whose privileges the session holds, itself first: the session user and every role
    /// it inherits, transitively, nearest first. A row-level security policy's role list is matched
    /// against these.
    #[must_use]
    pub fn privileged_roles(&self) -> &[String] {
        &self.nearest_first
    }

    /// Whether the session effectively holds the role named `owner` — pure ownership, given an
    /// already-resolved owner name. Deliberately does **not** fold in the superuser flag: ownership
    /// and superuser are distinct, and every caller that treats a superuser as able-to-do-anything
    /// checks [`is_superuser`](Self::is_superuser) separately first. Matches the historical
    /// `owns_object`, whose result was exactly `effective.contains(owner)`.
    #[must_use]
    pub fn owns(&self, owner: &str) -> bool {
        self.effective.contains(owner)
    }

    /// The privilege decision over already-fetched inputs: superuser, or owner, or a matching
    /// grant held by an effective role (or `PUBLIC`). `grantable_only` narrows the grant match to
    /// grantable grants (the `may_grant` rule). Pure — no scan — so the same logic serves the
    /// cached catalog path and the free-function path identically.
    #[must_use]
    pub fn decide(
        &self,
        owner: &str,
        grants: &[GrantRecord],
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
        grantable_only: bool,
    ) -> bool {
        if self.owns(owner) {
            return true;
        }
        grants.iter().any(|g| {
            g.kind == kind
                && g.object == object
                && g.privilege == privilege
                && (!grantable_only || g.grantable)
                && match &g.grantee {
                    Grantee::Public => true,
                    Grantee::Role(name) => self.effective.contains(name),
                }
        })
    }

    /// [`decide`](Self::decide), fetching the object's owner and the grant list itself.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn has_privilege(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        if self.superuser {
            return Ok(true);
        }
        if is_ambiguous(engine, kind, object) {
            return Ok(false);
        }
        let owner = self.owner_of(engine, txn, kind, object)?;
        let grants = self.grants(engine, txn, kind, object)?;
        if self.decide(&owner, &grants, kind, object, privilege, false) {
            return Ok(true);
        }
        // A built-in grant to `PUBLIC` that no catalog row records holds until it is revoked.
        let builtin = is_builtin_public_grant(kind, object, privilege)
            || unowned_sequence_grant(engine, txn, kind, object, privilege, || {
                self.recorded_owner(engine, txn, kind, object)
            })?;
        Ok(builtin && {
            let _latest = LatestReads::begin(engine, txn)?;
            !builtin_grant_revoked(engine, txn, kind, object, privilege)?
        })
    }

    /// Read the session's access to the columns of `object`: a table-wide privilege on the object
    /// grants every column, else each column grant to an effective role (or `PUBLIC`) grants its
    /// column.
    fn read_column_access(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        object: &str,
        privilege: Privilege,
    ) -> Result<ColumnAccess, Error> {
        let owner = self.owner_of(engine, txn, ObjectKind::Table, object)?;
        let table_grants = self.grants(engine, txn, ObjectKind::Table, object)?;
        let column_grants = self.column_grants(engine, txn)?;
        // A table-wide grant (or ownership, via `decide`) covers every column.
        let table_wide = self.decide(
            &owner,
            &table_grants,
            ObjectKind::Table,
            object,
            privilege,
            false,
        );
        let columns = column_grants
            .iter()
            .filter(|g| {
                g.object == object
                    && g.privilege == privilege
                    && match &g.grantee {
                        Grantee::Public => true,
                        Grantee::Role(name) => self.effective.contains(name),
                    }
            })
            .map(|g| g.column.clone())
            .collect();
        Ok(ColumnAccess {
            table_wide,
            columns,
        })
    }

    /// Whether the session may access `column` of table `object` with `privilege` — a table-wide
    /// grant, ownership, superuser, or a column grant on exactly this column.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn has_column_privilege(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        object: &str,
        column: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        if self.superuser {
            return Ok(true);
        }
        if is_ambiguous(engine, ObjectKind::Table, object) {
            return Ok(false);
        }
        let key = (txn, object.to_owned(), privilege);
        let known = self.reads().columns.get(&key).map(|a| a.covers(column));
        if let Some(covered) = known {
            return Ok(covered);
        }
        let access = self.read_column_access(engine, txn, object, privilege)?;
        let covered = access.covers(column);
        self.reads().columns.insert(key, access);
        Ok(covered)
    }

    /// Every column grant, as this session last read them in `txn`.
    fn column_grants(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Arc<[ColumnGrantRecord]>, Error> {
        if let Some((of, grants)) = &self.reads().column_grants
            && *of == txn
        {
            return Ok(Arc::clone(grants));
        }
        let grants: Arc<[ColumnGrantRecord]> = latest_column_grants(engine, txn)?.into();
        self.reads().column_grants = Some((txn, Arc::clone(&grants)));
        Ok(grants)
    }

    /// What has been read of the access catalogs so far.
    fn reads(&self) -> MutexGuard<'_, AccessReads> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The owner of `object`, as this session last read it in `txn`.
    fn owner_of(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
    ) -> Result<String, Error> {
        Ok(self
            .recorded_owner(engine, txn, kind, object)?
            .unwrap_or_else(|| crate::BOOTSTRAP_SUPERUSER.to_owned()))
    }

    /// The owner recorded for `object`, as this session last read it in `txn`.
    ///
    /// Privileges are decided on the access catalogs as last committed (plus the transaction's own
    /// changes), whatever the transaction's snapshot: a grant, a revoke or an owner change another
    /// session committed applies to the next statement of a `REPEATABLE READ` or `SERIALIZABLE`
    /// transaction as it does to a `READ COMMITTED` one.
    fn recorded_owner(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
    ) -> Result<Option<String>, Error> {
        let key = (txn, kind, object.to_owned());
        if let Some(owner) = self.reads().owners.get(&key) {
            return Ok(owner.clone());
        }
        let owner = latest_recorded_owner(engine, txn, kind, object)?;
        self.reads().owners.insert(key, owner.clone());
        Ok(owner)
    }

    /// The grants on `object`, as this session last read them in `txn`.
    fn grants(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
    ) -> Result<Arc<[GrantRecord]>, Error> {
        let key = (txn, kind, object.to_owned());
        if let Some(grants) = self.reads().grants.get(&key) {
            return Ok(Arc::clone(grants));
        }
        let grants: Arc<[GrantRecord]> = {
            let _latest = LatestReads::begin(engine, txn)?;
            grants_on(engine, txn, kind, object)?.into()
        };
        self.reads().grants.insert(key, Arc::clone(&grants));
        Ok(grants)
    }

    /// Whether the session may access *at least one* column of table `object` with `privilege` — the
    /// gate a query passes to bring a table into scope when it lacks the table-wide privilege (e.g.
    /// `SELECT count(*)` needs the privilege on the table or on some column).
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn has_any_column_privilege(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        if self.superuser {
            return Ok(true);
        }
        if is_ambiguous(engine, ObjectKind::Table, object) {
            return Ok(false);
        }
        let owner = self.owner_of(engine, txn, ObjectKind::Table, object)?;
        let table_grants = self.grants(engine, txn, ObjectKind::Table, object)?;
        if self.decide(
            &owner,
            &table_grants,
            ObjectKind::Table,
            object,
            privilege,
            false,
        ) {
            return Ok(true);
        }
        let column_grants = latest_column_grants(engine, txn)?;
        Ok(column_grants.iter().any(|g| {
            g.object == object
                && g.privilege == privilege
                && match &g.grantee {
                    Grantee::Public => true,
                    Grantee::Role(name) => self.effective.contains(name),
                }
        }))
    }

    /// The grant-option variant of [`has_privilege`](Self::has_privilege) (`may_grant`).
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn may_grant(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, Error> {
        if self.superuser {
            return Ok(true);
        }
        if is_ambiguous(engine, kind, object) {
            return Ok(false);
        }
        let owner = self.owner_of(engine, txn, kind, object)?;
        let grants = self.grants(engine, txn, kind, object)?;
        Ok(self.decide(&owner, &grants, kind, object, privilege, true))
    }

    /// Read the recorded owners of, and the grants on, every one of `objects` at once, as last
    /// committed, so the checks that follow ask nothing more of the catalogs: one pass over each
    /// catalog for a statement reaching many objects (`ALL TABLES IN SCHEMA`), not one per object.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn read_ahead(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        objects: &[(ObjectKind, String)],
    ) -> Result<(), Error> {
        let mut grants: HashMap<(ObjectKind, String), Vec<GrantRecord>> = objects
            .iter()
            .map(|(kind, object)| ((*kind, object.clone()), Vec::new()))
            .collect();
        let owners = {
            let _latest = LatestReads::begin(engine, txn)?;
            let owners = recorded_owners(engine, txn, objects)?;
            if let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? {
                let mut scan = engine.scan(txn, cat.id)?;
                while let Some((_, bytes)) = scan.try_next()? {
                    if let Some(grant) = decode_grant(&bytes)?
                        && let Some(held) = grants.get_mut(&(grant.kind, grant.object.clone()))
                        && !is_ambiguous(engine, grant.kind, &grant.object)
                    {
                        held.push(grant);
                    }
                }
            }
            owners
        };
        let mut reads = self.reads();
        for ((kind, object), owner) in owners {
            reads.owners.insert((txn, kind, object), owner);
        }
        for ((kind, object), held) in grants {
            reads.grants.insert((txn, kind, object), held.into());
        }
        drop(reads);
        Ok(())
    }

    /// The role a grant of `privilege` on `object` by this session is recorded as given by, or
    /// `None` when the session may not pass the privilege on.
    ///
    /// As in the reference, the grant comes from where the grant option comes from: the object's
    /// owner when the session is a superuser or holds the owner's rights (itself or through a role
    /// it inherits); else the session's own role when that holds the privilege with grant option;
    /// else the nearest role the session inherits that does. Revoking that role's privilege or
    /// grant option then reaches the grant. An option held only by `PUBLIC` is the session's own.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn grantor_for(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<Option<String>, Error> {
        let owner = self.owner_of(engine, txn, kind, object)?;
        if self.superuser || self.owns(&owner) {
            return Ok(Some(owner));
        }
        let grants = self.grants(engine, txn, kind, object)?;
        let options: Vec<&Grantee> = grants
            .iter()
            .filter(|g| {
                g.kind == kind && g.object == object && g.privilege == privilege && g.grantable
            })
            .map(|g| &g.grantee)
            .collect();
        let held_by = |role: &str| {
            options
                .iter()
                .any(|grantee| matches!(grantee, Grantee::Role(name) if name == role))
        };
        if let Some(role) = self.nearest_first.iter().find(|role| held_by(role)) {
            return Ok(Some(role.clone()));
        }
        let public = options.iter().any(|grantee| **grantee == Grantee::Public);
        Ok(public
            .then(|| self.nearest_first.first().cloned())
            .flatten())
    }

    /// Whether the session owns `object`, fetching its owner.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn owns_object(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        kind: ObjectKind,
        object: &str,
    ) -> Result<bool, Error> {
        Ok(self.owns(&self.owner_of(engine, txn, kind, object)?))
    }

    /// Whether the session may assume `role` — a superuser, or a role it effectively holds.
    #[must_use]
    pub fn may_assume_role(&self, role: &str) -> bool {
        // `SET ROLE` eligibility follows the full membership closure, not the inherit-gated
        // `effective` set: a `NOINHERIT` role is a member of its roles and may switch into them,
        // it just does not wield their privileges automatically.
        self.superuser || self.assumable.contains(role)
    }
}

/// The roles a session acts as, by the bytes their names are stored as: a catalog row is matched
/// against them before any of its text is read. A role name is UTF-8, so a stored name that is not
/// UTF-8 matches none of them, as it would match no name once read as text.
struct ActingRoles<'a> {
    /// The names, in byte order (the order of the session's set).
    names: Vec<&'a [u8]>,
}

impl<'a> ActingRoles<'a> {
    /// The roles `session` acts as.
    fn of(session: &'a ResolvedSession) -> Self {
        Self {
            names: session.effective.iter().map(String::as_bytes).collect(),
        }
    }

    /// Whether `name`, as stored, is one of the roles.
    fn contains(&self, name: &[u8]) -> bool {
        self.names.binary_search(&name).is_ok()
    }

    /// Whether a grant to `grantee`, as stored, is held by the session: a grant to `PUBLIC` or to
    /// one of the roles.
    fn hold_grants_to(&self, grantee: &[u8]) -> bool {
        grantee == PUBLIC_GRANTEE.as_bytes() || self.contains(grantee)
    }
}

/// Whether the `kind` key `object` of `engine` is one an earlier release could give to two objects
/// (see [`crate::executor::ambiguous_keys`]).
fn is_ambiguous(engine: &dyn StorageEngine, kind: ObjectKind, object: &str) -> bool {
    crate::executor::ambiguous_keys::is_ambiguous(engine, kind, object)
}

/// The 64-bit FNV-1a hash of an owner row's kind and object as stored, a byte UTF-8 never holds
/// between them so no two pairs of names run together.
fn owner_row_hash(kind: &[u8], object: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    kind.iter()
        .chain(&[0xff])
        .chain(object)
        .fold(OFFSET, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(PRIME)
        })
}

/// What one session may do to every object, read once from the access catalogs as last committed.
///
/// A statement that decides for many objects at once (an `information_schema` view lists every
/// table, routine or trigger the session may see) asks this book instead of reading the catalogs
/// per object: loading it reads the owner, grant, column grant and revoked-default catalogs once
/// each, keeping only the grants held by a role the session acts as or by `PUBLIC`. Every answer
/// is the one [`ResolvedSession::has_privilege`] gives for the same object.
#[derive(Debug)]
pub struct AccessBook {
    /// The session the book answers for.
    session: ResolvedSession,
    /// The recorded owner of each object with an owner row, per object name and kind (two rows
    /// that disagree read as the bootstrap superuser's, as in [`recorded_owner`]).
    owners: HashMap<String, Vec<(ObjectKind, String)>>,
    /// The privileges the session holds through a grant, per object name.
    held: HashMap<String, Vec<(ObjectKind, Privilege)>>,
    /// The column privileges the session holds through a column grant, per table.
    column_held: HashMap<String, Vec<(String, Privilege)>>,
    /// The built-in `PUBLIC` grants that have been revoked, per object name.
    revoked: HashMap<String, Vec<(ObjectKind, Privilege)>>,
    /// The sequences recorded as predating owner records, if that record exists.
    legacy_sequences: Option<HashSet<String>>,
    /// The keys an earlier release could give to two objects (see
    /// [`crate::executor::ambiguous_keys`]): an object under one is a superuser's alone.
    ambiguous: Option<Arc<crate::executor::AmbiguousKeys>>,
    /// The hash that stands for an owner row naming a role the session does not act as (see
    /// [`Self::read_owners`]).
    hash: fn(&[u8], &[u8]) -> u64,
}

impl AccessBook {
    /// Read the access catalogs for `user`. A superuser's book reads nothing more than the role
    /// catalogs: it holds everything.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn load(engine: &dyn StorageEngine, txn: TxnId, user: &str) -> Result<Self, Error> {
        Self::load_hashed(engine, txn, user, owner_row_hash)
    }

    /// [`Self::load`] under a hash every owner row shares, so each object the session owns is read
    /// again exactly.
    #[cfg(test)]
    pub(crate) fn load_colliding(
        engine: &dyn StorageEngine,
        txn: TxnId,
        user: &str,
    ) -> Result<Self, Error> {
        Self::load_hashed(engine, txn, user, |_, _| 0)
    }

    /// [`Self::load`] with the hash that stands for an owner row the session does not act as (see
    /// [`Self::read_owners`]); a test passes one under which every row collides.
    fn load_hashed(
        engine: &dyn StorageEngine,
        txn: TxnId,
        user: &str,
        hash: fn(&[u8], &[u8]) -> u64,
    ) -> Result<Self, Error> {
        let session = ResolvedSession::resolve(engine, txn, user)?;
        let mut book = Self {
            session,
            owners: HashMap::new(),
            held: HashMap::new(),
            column_held: HashMap::new(),
            revoked: HashMap::new(),
            legacy_sequences: None,
            ambiguous: None,
            hash,
        };
        if book.session.is_superuser() {
            return Ok(book);
        }
        book.ambiguous = crate::executor::ambiguous_keys::of(engine);
        let _latest = LatestReads::begin(engine, txn)?;
        let acting = ActingRoles::of(&book.session);
        book.owners = Self::read_owners(engine, txn, &acting, hash)?;
        // Only the grants held by a role the session acts as or by `PUBLIC` are kept. The grantee
        // is compared as stored before anything else of the row is read, so the rows of every
        // other grantee are neither checked as text nor copied.
        if let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? {
            let mut scan = engine.scan(txn, cat.id)?;
            while let Some((_, bytes)) = scan.try_next()? {
                if let Some([grantee]) = row::leading_fields(&bytes)
                    && acting.hold_grants_to(grantee)
                    && let Some([_, kind, object, privilege]) = row::leading_texts(&bytes)
                    && let Some(kind) = ObjectKind::from_catalog(kind)
                    && let Some(privilege) = Privilege::from_catalog(privilege)
                {
                    book.held
                        .entry(object.to_owned())
                        .or_default()
                        .push((kind, privilege));
                }
            }
        }
        if let Some(cat) = engine.lookup_table_as_of(txn, COLUMN_PRIVILEGE_CATALOG)? {
            let mut scan = engine.scan(txn, cat.id)?;
            while let Some((_, bytes)) = scan.try_next()? {
                if let Some([grantee]) = row::leading_fields(&bytes)
                    && acting.hold_grants_to(grantee)
                    && let Some([_, object, column, privilege]) = row::leading_texts(&bytes)
                    && let Some(privilege) = Privilege::from_catalog(privilege)
                {
                    book.column_held
                        .entry(object.to_owned())
                        .or_default()
                        .push((column.to_owned(), privilege));
                }
            }
        }
        if let Some(cat) = engine.lookup_table_as_of(txn, REVOKED_DEFAULT_CATALOG)? {
            let mut scan = engine.scan(txn, cat.id)?;
            while let Some((_, bytes)) = scan.try_next()? {
                if let Some([kind, object, privilege]) = row::leading_texts(&bytes)
                    && let Some(kind) = ObjectKind::from_catalog(kind)
                    && let Some(privilege) = Privilege::from_catalog(privilege)
                {
                    book.revoked
                        .entry(object.to_owned())
                        .or_default()
                        .push((kind, privilege));
                }
            }
        }
        book.legacy_sequences = legacy_sequence_names(engine, txn)?;
        Ok(book)
    }

    /// Read the owners that decide anything for the session: the owner rows naming a role it acts
    /// as. A row naming any other owner only matters when it disagrees with one of those (two rows
    /// that disagree read as the bootstrap superuser's), so such a row is matched by its stored
    /// bytes, never read as text, and only `hash` of its kind and object is kept. An object one of
    /// those hashes may stand for is read again exactly, so a hash two objects share costs a read
    /// and never changes an answer.
    ///
    /// A session that acts as the bootstrap superuser (a member of it) owns every object with no
    /// owner row, as [`ResolvedSession::has_privilege`] reads such an object as the bootstrap
    /// superuser's. For it, an object with no row and an object whose row names another role must
    /// not look alike, so every row is read.
    ///
    /// The rows are read in the mode `txn` reads in: as last committed when the caller reads so,
    /// else at `txn`'s snapshot.
    fn read_owners(
        engine: &dyn StorageEngine,
        txn: TxnId,
        acting: &ActingRoles<'_>,
        hash: fn(&[u8], &[u8]) -> u64,
    ) -> Result<HashMap<String, Vec<(ObjectKind, String)>>, Error> {
        let mut owners: HashMap<String, Vec<(ObjectKind, String)>> = HashMap::new();
        let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? else {
            return Ok(owners);
        };
        let every_row = acting.contains(crate::BOOTSTRAP_SUPERUSER.as_bytes());
        let mut others: Vec<u64> = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            let Some([k, object, owner]) = row::leading_fields(&bytes) else {
                continue;
            };
            if !every_row && !acting.contains(owner) {
                others.push(hash(k, object));
                continue;
            }
            let Some([k, object, owner]) = row::leading_texts(&bytes) else {
                continue;
            };
            let Some(kind) = ObjectKind::from_catalog(k) else {
                continue;
            };
            let kinds = owners.entry(object.to_owned()).or_default();
            match kinds.iter_mut().find(|(seen_kind, _)| *seen_kind == kind) {
                Some((_, seen)) if seen != owner => {
                    crate::BOOTSTRAP_SUPERUSER.clone_into(seen);
                },
                Some(_) => {},
                None => kinds.push((kind, owner.to_owned())),
            }
        }
        drop(scan);
        if others.is_empty() || owners.is_empty() {
            return Ok(owners);
        }
        others.sort_unstable();
        for (object, kinds) in &mut owners {
            for (kind, owner) in kinds.iter_mut() {
                if others
                    .binary_search(&hash(kind.as_str().as_bytes(), object.as_bytes()))
                    .is_ok()
                {
                    *owner = recorded_owner(engine, txn, *kind, object)?
                        .unwrap_or_else(|| crate::BOOTSTRAP_SUPERUSER.to_owned());
                }
            }
        }
        Ok(owners)
    }

    /// Whether the session is a superuser.
    #[must_use]
    pub const fn is_superuser(&self) -> bool {
        self.session.is_superuser()
    }

    /// Whether the `kind` key `object` is one an earlier release could give to two objects, so
    /// none of its rows is used (a superuser's book never asks).
    fn shut(&self, kind: ObjectKind, object: &str) -> bool {
        self.ambiguous
            .as_ref()
            .is_some_and(|keys| keys.contains(kind, object))
    }

    /// The owner recorded for `object`, if it has an owner row.
    fn recorded_owner(&self, kind: ObjectKind, object: &str) -> Option<&str> {
        owner_in(&self.owners, kind, object)
    }

    /// Whether the session owns `object` (a role it acts as is its owner) or is a superuser, which
    /// counts as a member of every role. An object with no owner row is the bootstrap
    /// superuser's.
    #[must_use]
    pub fn owns(&self, kind: ObjectKind, object: &str) -> bool {
        if self.shut(kind, object) {
            return self.session.is_superuser();
        }
        self.session.is_superuser()
            || self.session.owns(
                self.recorded_owner(kind, object)
                    .unwrap_or(crate::BOOTSTRAP_SUPERUSER),
            )
    }

    /// Who may read the definitions (a view's query, a routine's body, a check clause) that `txn`
    /// reads at its snapshot.
    #[must_use]
    pub(crate) const fn definitions<'b>(
        &'b self,
        engine: &'b dyn StorageEngine,
        txn: TxnId,
    ) -> DefinitionOwners<'b> {
        DefinitionOwners {
            book: self,
            engine,
            txn,
            at_snapshot: None,
        }
    }

    /// Whether the session holds any of `privileges` on `object`: a superuser, its owner, a grant
    /// to a role it acts as or to `PUBLIC`, or a built-in `PUBLIC` grant that has not been
    /// revoked.
    #[must_use]
    pub fn holds_any(&self, kind: ObjectKind, object: &str, privileges: &[Privilege]) -> bool {
        if self.owns(kind, object) {
            return true;
        }
        if self.shut(kind, object) {
            return false;
        }
        if self.held.get(object).is_some_and(|held| {
            held.iter()
                .any(|(k, p)| *k == kind && privileges.contains(p))
        }) {
            return true;
        }
        privileges.iter().any(|&privilege| {
            let builtin = is_builtin_public_grant(kind, object, privilege)
                || (kind == ObjectKind::Sequence
                    && privilege.applies_to(kind)
                    && self.recorded_owner(kind, object).is_none()
                    && self
                        .legacy_sequences
                        .as_ref()
                        .is_some_and(|names| names.contains(object)));
            builtin
                && !self
                    .revoked
                    .get(object)
                    .is_some_and(|revoked| revoked.contains(&(kind, privilege)))
        })
    }

    /// Whether the session holds any of `privileges` on column `column` of table `object`: on the
    /// whole table (ownership included) or through a grant on the column.
    #[must_use]
    pub fn holds_on_column(&self, object: &str, column: &str, privileges: &[Privilege]) -> bool {
        self.holds_any(ObjectKind::Table, object, privileges)
            || !self.shut(ObjectKind::Table, object)
                && self.column_held.get(object).is_some_and(|held| {
                    held.iter()
                        .any(|(c, p)| c == column && privileges.contains(p))
                })
    }

    /// Whether the session holds any of `privileges` on table `object` or on some column of it.
    #[must_use]
    pub fn holds_on_any_column(&self, object: &str, privileges: &[Privilege]) -> bool {
        self.holds_any(ObjectKind::Table, object, privileges)
            || !self.shut(ObjectKind::Table, object)
                && self
                    .column_held
                    .get(object)
                    .is_some_and(|held| held.iter().any(|(_, p)| privileges.contains(p)))
    }
}

/// The owner `owners` records for the `kind` object `object`, if it has an owner row.
fn owner_in<'o>(
    owners: &'o HashMap<String, Vec<(ObjectKind, String)>>,
    kind: ObjectKind,
    object: &str,
) -> Option<&'o str> {
    owners
        .get(object)?
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, owner)| owner.as_str())
}

/// Whether a session may read an object's definition.
///
/// An [`AccessBook`] reads owners as last committed, while a statement reads an object's
/// definition at its transaction's snapshot, which in a `REPEATABLE READ` or `SERIALIZABLE`
/// transaction may be older: the object of that name may since have been dropped and made again
/// by another role. A definition is shown only to a session that owns the object both as last
/// committed and at the snapshot the definition is read at. The owners at the snapshot are read
/// once, when the first object the session owns as last committed is asked about.
pub(crate) struct DefinitionOwners<'b> {
    /// The session's book, its owners as last committed.
    book: &'b AccessBook,
    /// The engine the definitions are read from.
    engine: &'b dyn StorageEngine,
    /// The transaction whose snapshot the definitions are read at.
    txn: TxnId,
    /// The owner rows naming a role the session acts as, at `txn`'s snapshot, once read.
    at_snapshot: Option<HashMap<String, Vec<(ObjectKind, String)>>>,
}

impl DefinitionOwners<'_> {
    /// Whether the session may read the definition of the `kind` object `object`: it is a
    /// superuser, or owns the object as last committed and at the transaction's snapshot.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub(crate) fn owns(&mut self, kind: ObjectKind, object: &str) -> Result<bool, Error> {
        if !self.book.owns(kind, object) {
            return Ok(false);
        }
        if self.book.is_superuser() {
            return Ok(true);
        }
        if self.at_snapshot.is_none() {
            self.at_snapshot = Some(AccessBook::read_owners(
                self.engine,
                self.txn,
                &ActingRoles::of(&self.book.session),
                self.book.hash,
            )?);
        }
        let owner = self
            .at_snapshot
            .as_ref()
            .and_then(|owners| owner_in(owners, kind, object));
        Ok(self
            .book
            .session
            .owns(owner.unwrap_or(crate::BOOTSTRAP_SUPERUSER)))
    }
}

/// Whether granting membership in `role` to `member` would close a cycle — that is, whether
/// `role` is already reachable from `member`'s side of the graph.
///
/// Cycles are refused because a cycle makes "which privileges does this role have" answer itself:
/// every role in the loop would hold every other's privileges, which is never what the operator
/// meant to write.
///
/// # Errors
/// Propagates storage errors.
pub fn would_create_cycle(
    engine: &dyn StorageEngine,
    txn: TxnId,
    role: &str,
    member: &str,
) -> Result<bool, Error> {
    if role == member {
        return Ok(true);
    }
    // The grant adds the edge `role -> member` ("member inherits from role"). That closes a loop
    // exactly when `role` is *already* reachable from `member` along existing edges — so the walk
    // starts at `member` and looks for `role`, following each edge from its role to its member.
    //
    // Walking the other way round would miss the two-role case entirely: with `a -> b` present,
    // `GRANT b TO a` has no edges leading out of `b` to find, yet plainly closes the cycle.
    //
    // The walk ignores the inherit flag: a cycle is structurally wrong whether or not privileges
    // would flow around it.
    let memberships = all_memberships(engine, txn)?;
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(member.to_owned());
    let mut frontier = vec![member.to_owned()];
    while let Some(current) = frontier.pop() {
        for edge in memberships.iter().filter(|e| e.role == current) {
            if edge.member == role {
                return Ok(true);
            }
            if seen.insert(edge.member.clone()) {
                frontier.push(edge.member.clone());
            }
        }
    }
    Ok(false)
}

// === Ownership ============================================================

/// Record `owner` as the owner of an object, replacing any previous record.
///
/// The owner's name is held shared until `txn` ends (see [`claim_role_names`]), as every statement
/// that writes a role's name into a catalog holds it: a concurrent `DROP ROLE` or rename of that
/// name, and this write, do not both commit.
///
/// # Errors
/// `40001` while another transaction creates, drops or renames a role of that name; propagates
/// storage errors.
pub fn set_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    owner: &str,
) -> Result<(), Error> {
    claim_role_names(
        engine,
        txn,
        std::iter::once(owner),
        nusadb_core::engine::RowLockMode::Shared,
    )?;
    clear_owner(engine, txn, kind, object)?;
    let cat = ensure_owner_catalog(engine, txn)?;
    let row = [
        ast::Value::Text(kind.as_str().to_owned()),
        ast::Value::Text(object.to_owned()),
        ast::Value::Text(owner.to_owned()),
    ];
    let bytes = row::encode(&row, &OWNER_SCHEMA)?;
    engine.insert(txn, cat, &bytes)?;
    Ok(())
}

/// Forget an object's owner — used when the object is dropped.
///
/// # Errors
/// Propagates storage errors.
pub fn clear_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<bool, Error> {
    clear_owners_matching(engine, txn, kind, Some(object), |o| o == object)
}

/// Forget the owner of every `kind` object whose name satisfies `pick`, in one pass over the
/// catalog: how a statement dropping many objects at once clears them. Returns whether any was
/// recorded.
///
/// # Errors
/// Propagates storage errors.
pub fn clear_owners_where(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    pick: impl Fn(&str) -> bool,
) -> Result<bool, Error> {
    clear_owners_matching(engine, txn, kind, None, pick)
}

/// [`clear_owners_where`], skipping without decoding a row that cannot hold `needle` when given.
fn clear_owners_matching(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    needle: Option<&str>,
    pick: impl Fn(&str) -> bool,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if needle.is_some_and(|needle| !may_name(&bytes, needle)) {
            continue;
        }
        let row = row::decode(&bytes, &OWNER_SCHEMA)?;
        if matches!((row.first(), row.get(1)),
            (Some(ast::Value::Text(k)), Some(ast::Value::Text(o)))
                if k == kind.as_str() && pick(o))
        {
            victims.push(tid);
        }
    }
    drop(scan);
    let present = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(present)
}

/// The owner of an object.
///
/// An object with no recorded owner — one created before this catalog existed — reports the
/// bootstrap superuser. See the module note: unowned must not mean unprotected.
///
/// # Errors
/// Propagates storage errors.
pub fn object_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<String, Error> {
    Ok(recorded_owner(engine, txn, kind, object)?
        .unwrap_or_else(|| crate::BOOTSTRAP_SUPERUSER.to_owned()))
}

/// [`object_owner`] of the object `name` of `schema` of `kind`.
///
/// Its key is built as its kind keeps it: `schema.name` for a table, view or materialized view,
/// the name alone for a schema, and the name, qualified outside the default schema, for anything
/// else.
///
/// # Errors
/// Propagates storage errors.
pub fn owner_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    schema: &str,
    name: &str,
) -> Result<String, Error> {
    let key = match kind {
        ObjectKind::Table => format!("{schema}.{name}"),
        ObjectKind::Schema | ObjectKind::Database => name.to_owned(),
        _ => crate::analyzer::qualified_display(schema, name),
    };
    object_owner(engine, txn, kind, &key)
}

/// Whether a role other than `owner` and the superusers holds `CREATE` on the schema `schema`,
/// through a grant to it or to `PUBLIC` (the built-in one on `public` included).
///
/// # Errors
/// Propagates storage errors.
pub fn schema_create_shared(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    owner: &str,
) -> Result<bool, Error> {
    if schema == nusadb_core::PUBLIC_SCHEMA {
        return Ok(true);
    }
    for grant in grants_on(engine, txn, ObjectKind::Schema, schema)? {
        if grant.privilege != Privilege::Create {
            continue;
        }
        match &grant.grantee {
            Grantee::Public => return Ok(true),
            Grantee::Role(role) if role != owner && !role_is_superuser(engine, txn, role) => {
                return Ok(true);
            },
            Grantee::Role(_) => {},
        }
    }
    Ok(false)
}

/// Whether `role` is a superuser, directly or through a membership; `false` when its row cannot be
/// read.
#[must_use]
pub fn role_is_superuser(engine: &dyn StorageEngine, txn: TxnId, role: &str) -> bool {
    principal(engine, txn, role).is_ok_and(|p| p.superuser)
}

/// The owners of every object as `txn` reads them, by kind and key, while
/// [`with_owner_snapshot`] runs; the bootstrap superuser for an object with two owner rows.
type OwnerSnapshot = (TxnId, HashMap<(&'static str, String), String>);

thread_local! {
    static OWNER_SNAPSHOT: std::cell::RefCell<Option<OwnerSnapshot>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with the owner catalog read once, under `txn`.
///
/// Every [`recorded_owner`] `f` asks on this thread under `txn` reads that copy instead of the
/// catalog. Only for work that writes no owner row while it runs, such as completing the records
/// of routines as a database opens.
///
/// # Errors
/// Storage errors reading the catalog, and whatever `f` returns.
pub fn with_owner_snapshot<T>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    f: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            OWNER_SNAPSHOT.with(|cell| cell.borrow_mut().take());
        }
    }
    let mut owners: HashMap<(&'static str, String), String> = HashMap::new();
    if let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? {
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            let row = row::decode(&bytes, &OWNER_SCHEMA)?;
            let [
                ast::Value::Text(k),
                ast::Value::Text(object),
                ast::Value::Text(owner),
            ] = row.as_slice()
            else {
                continue;
            };
            let Some(kind) = ObjectKind::from_catalog(k) else {
                continue;
            };
            owners
                .entry((kind.as_str(), object.clone()))
                .and_modify(|seen| {
                    if seen != owner {
                        crate::BOOTSTRAP_SUPERUSER.clone_into(seen);
                    }
                })
                .or_insert_with(|| owner.clone());
        }
    }
    OWNER_SNAPSHOT.with(|cell| *cell.borrow_mut() = Some((txn, owners)));
    let _clear = Clear;
    f()
}

/// The owner the catalog records for an object, or `None` for an object with no row.
///
/// An object has one owner row. Should the catalog hold rows naming two owners for it (an earlier
/// build of this release could write them when two sessions created the name at once), no row is
/// preferred over another: the object reads as the bootstrap superuser's until a superuser gives it
/// an owner with `ALTER ... OWNER TO`, which replaces them all.
///
/// # Errors
/// Propagates storage errors.
pub fn recorded_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<Option<String>, Error> {
    if is_ambiguous(engine, kind, object) {
        return Ok(Some(crate::BOOTSTRAP_SUPERUSER.to_owned()));
    }
    if let Some(found) = OWNER_SNAPSHOT.with(|cell| {
        cell.borrow().as_ref().and_then(|(of, owners)| {
            (*of == txn).then(|| owners.get(&(kind.as_str(), object.to_owned())).cloned())
        })
    }) {
        return Ok(found);
    }
    let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? else {
        return Ok(None);
    };
    let mut found: Option<String> = None;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if !may_name(&bytes, object) {
            continue;
        }
        let row = row::decode(&bytes, &OWNER_SCHEMA)?;
        if let [
            ast::Value::Text(k),
            ast::Value::Text(o),
            ast::Value::Text(owner),
        ] = row.as_slice()
            && k == kind.as_str()
            && o == object
        {
            match &found {
                Some(seen) if seen != owner => {
                    return Ok(Some(crate::BOOTSTRAP_SUPERUSER.to_owned()));
                },
                Some(_) => {},
                None => found = Some(owner.clone()),
            }
        }
    }
    Ok(found)
}

/// The owner a privilege decision reads for each of `objects`, in order.
///
/// That is the recorded one as last committed (plus `txn`'s own writes), else the bootstrap
/// superuser, as [`ResolvedSession::has_privilege`] reads it.
///
/// # Errors
/// Propagates storage errors.
pub fn decided_owners(
    engine: &dyn StorageEngine,
    txn: TxnId,
    objects: &[(ObjectKind, String)],
) -> Result<Vec<String>, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let found = recorded_owners(engine, txn, objects)?;
    Ok(objects
        .iter()
        .map(|object| {
            found
                .get(object)
                .cloned()
                .flatten()
                .unwrap_or_else(|| crate::BOOTSTRAP_SUPERUSER.to_owned())
        })
        .collect())
}

/// [`recorded_owner`] of each of `objects`, in one pass over the owner catalog.
///
/// # Errors
/// Propagates storage errors.
fn recorded_owners(
    engine: &dyn StorageEngine,
    txn: TxnId,
    objects: &[(ObjectKind, String)],
) -> Result<HashMap<(ObjectKind, String), Option<String>>, Error> {
    // Each object's place in `objects`, by kind and borrowed name.
    let places: HashMap<(ObjectKind, &str), usize> = objects
        .iter()
        .enumerate()
        .map(|(at, (kind, object))| ((*kind, object.as_str()), at))
        .collect();
    let mut found: Vec<Option<String>> = vec![None; objects.len()];
    if let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? {
        // A row of a kind none of `objects` has is passed over before its text is read.
        let mut kinds: Vec<&'static [u8]> = Vec::new();
        for (kind, _) in objects {
            if !kinds.contains(&kind.as_str().as_bytes()) {
                kinds.push(kind.as_str().as_bytes());
            }
        }
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            // A row that is not three text values is decoded in full, which refuses a malformed
            // one as a full read of the catalog does.
            let Some([k, ..]) = row::leading_fields::<3>(&bytes) else {
                row::decode(&bytes, &OWNER_SCHEMA)?;
                continue;
            };
            if !kinds.contains(&k) {
                continue;
            }
            let Some([k, o, owner]) = row::leading_texts(&bytes) else {
                row::decode(&bytes, &OWNER_SCHEMA)?;
                continue;
            };
            if let Some(kind) = ObjectKind::from_catalog(k)
                && let Some(&at) = places.get(&(kind, o))
                && let Some(slot) = found.get_mut(at)
            {
                // Two owner rows that disagree read as the bootstrap superuser's, as in
                // [`recorded_owner`].
                *slot = match slot.take() {
                    Some(seen) if seen != owner => Some(crate::BOOTSTRAP_SUPERUSER.to_owned()),
                    _ => Some(owner.to_owned()),
                };
            }
        }
    }
    // A key an earlier release could give to two objects reads as the bootstrap superuser's.
    if let Some(ambiguous) = crate::executor::ambiguous_keys::of(engine) {
        for ((kind, object), slot) in objects.iter().zip(found.iter_mut()) {
            if ambiguous.contains(*kind, object) {
                *slot = Some(crate::BOOTSTRAP_SUPERUSER.to_owned());
            }
        }
    }
    // An object listed twice has one place, its last, and that entry is the one kept.
    Ok(objects.iter().cloned().zip(found).collect())
}

/// [`object_owner`] of each of `objects` as last committed (or written by `txn`), whatever `txn`'s
/// snapshot, in one pass over the owner catalog however many objects there are.
///
/// # Errors
/// Propagates storage errors.
pub fn latest_owners(
    engine: &dyn StorageEngine,
    txn: TxnId,
    objects: &[(ObjectKind, String)],
) -> Result<HashMap<(ObjectKind, String), String>, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    Ok(recorded_owners(engine, txn, objects)?
        .into_iter()
        .map(|(object, owner)| {
            (
                object,
                owner.unwrap_or_else(|| crate::BOOTSTRAP_SUPERUSER.to_owned()),
            )
        })
        .collect())
}

/// [`recorded_owner`] as last committed (or written by `txn`), whatever `txn`'s snapshot.
///
/// # Errors
/// Propagates storage errors.
pub fn latest_recorded_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<Option<String>, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    recorded_owner(engine, txn, kind, object)
}

/// Every column grant as last committed (plus `txn`'s own), for a privilege decision (see
/// `ResolvedSession::recorded_owner`).
fn latest_column_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<ColumnGrantRecord>, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let mut grants = all_column_grants(engine, txn)?;
    if let Some(ambiguous) = crate::executor::ambiguous_keys::of(engine) {
        grants.retain(|g| !ambiguous.contains(ObjectKind::Table, &g.object));
    }
    Ok(grants)
}

/// While it lives, `txn` reads the latest committed rows plus its own writes.
pub(crate) struct LatestReads<'e> {
    engine: &'e dyn StorageEngine,
    txn: TxnId,
}

impl<'e> LatestReads<'e> {
    /// Start reading the latest committed state in `txn`.
    pub(crate) fn begin(engine: &'e dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        engine.begin_fresh_reads(txn)?;
        Ok(Self { engine, txn })
    }
}

impl Drop for LatestReads<'_> {
    fn drop(&mut self) {
        let _ = self.engine.end_fresh_reads(self.txn);
    }
}

/// Every `(kind, object)` the owner catalog records for `owner`.
///
/// # Errors
/// Propagates storage errors.
pub fn objects_owned_by(
    engine: &dyn StorageEngine,
    txn: TxnId,
    owner: &str,
) -> Result<Vec<(ObjectKind, String)>, Error> {
    let mut owned = Vec::new();
    let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? else {
        return Ok(owned);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &OWNER_SCHEMA)?;
        if let [
            ast::Value::Text(k),
            ast::Value::Text(o),
            ast::Value::Text(who),
        ] = row.as_slice()
            && who == owner
            && let Some(kind) = ObjectKind::from_catalog(k)
        {
            owned.push((kind, o.clone()));
        }
    }
    Ok(owned)
}

/// Every `kind` object with a recorded owner whose name satisfies `pick`.
///
/// # Errors
/// Propagates storage errors.
pub fn owned_objects_where(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    pick: impl Fn(&str) -> bool,
) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? else {
        return Ok(out);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &OWNER_SCHEMA)?;
        if let [ast::Value::Text(k), ast::Value::Text(o), ..] = row.as_slice()
            && k == kind.as_str()
            && pick(o)
        {
            out.push(o.clone());
        }
    }
    Ok(out)
}

/// Remove every grant on a `kind` object whose name satisfies `pick`.
///
/// For a table its column grants go too, in one pass over each privilege catalog. For work no
/// statement races, such as clearing what a dead session left as a database opens.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_grants_where(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    pick: impl Fn(&str) -> bool,
) -> Result<(), Error> {
    delete_grants_matching(engine, txn, kind, None, pick)
}

/// Rename an object's ownership record, keeping the owner. Called from `ALTER ... RENAME` so a
/// renamed object does not silently revert to the unowned (superuser-only) default.
///
/// # Errors
/// Propagates storage errors.
pub fn rename_owned_object(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    from: &str,
    to: &str,
) -> Result<(), Error> {
    // The grants under both names are held, and any left under the new name by an object that is
    // gone are dropped before the renamed object brings its own.
    claim_grants(engine, txn, [(kind, from), (kind, to)])?;
    forget_grants_left_under(engine, txn, kind, to)?;
    // The rows under a key an earlier release could give to two objects may be the other
    // object's: none of them follows the rename, and the renamed object reads as the bootstrap
    // superuser's until a superuser gives it an owner.
    if is_ambiguous(engine, kind, from) {
        clear_owner(engine, txn, kind, to)?;
        return Ok(());
    }
    let owner = object_owner(engine, txn, kind, from)?;
    // A row an object that is gone left under the new name is not the renamed object's: it goes
    // even when the object brings no owner row of its own, which then reads as the bootstrap
    // superuser's as it did under its old name. A key another object shares keeps its rows.
    if !is_ambiguous(engine, kind, to) {
        clear_owner(engine, txn, kind, to)?;
    }
    if clear_owner(engine, txn, kind, from)? {
        set_owner(engine, txn, kind, to, &owner)?;
    }
    rename_object_grants(engine, txn, kind, from, to)
}

// === Grants ===============================================================

/// Every stored grant.
///
/// # Errors
/// Propagates storage errors. Rows naming an unknown privilege or object kind are skipped: an
/// entry that cannot be understood must not be treated as permission.
pub fn all_grants(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<GrantRecord>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &PRIVILEGE_SCHEMA)?;
        if let [
            ast::Value::Text(grantee),
            ast::Value::Text(kind),
            ast::Value::Text(object),
            ast::Value::Text(privilege),
            ast::Value::Text(grantor),
            ast::Value::Text(grantable),
        ] = row.as_slice()
            && let Some(kind) = ObjectKind::from_catalog(kind)
            && let Some(privilege) = Privilege::from_catalog(privilege)
        {
            out.push(GrantRecord {
                grantee: Grantee::from_catalog(grantee),
                kind,
                object: object.clone(),
                privilege,
                grantor: grantor.clone(),
                grantable: grantable == TRUE,
            });
        }
    }
    Ok(out)
}

/// The stored grants on the `kind` object `object`.
///
/// # Errors
/// Propagates storage errors. Unreadable rows are skipped, as in [`all_grants`].
fn grants_on(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<Vec<GrantRecord>, Error> {
    if is_ambiguous(engine, kind, object) {
        return Ok(Vec::new());
    }
    let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if !may_name(&bytes, object) {
            continue;
        }
        if let Some(grant) = decode_grant(&bytes)?
            && grant.kind == kind
            && grant.object == object
        {
            out.push(grant);
        }
    }
    Ok(out)
}

/// One row of [`PRIVILEGE_CATALOG`], or `None` when it names an unknown kind or privilege.
fn decode_grant(bytes: &[u8]) -> Result<Option<GrantRecord>, Error> {
    let row = row::decode(bytes, &PRIVILEGE_SCHEMA)?;
    let [
        ast::Value::Text(grantee),
        ast::Value::Text(kind),
        ast::Value::Text(object),
        ast::Value::Text(privilege),
        ast::Value::Text(grantor),
        ast::Value::Text(grantable),
    ] = row.as_slice()
    else {
        return Ok(None);
    };
    let (Some(kind), Some(privilege)) = (
        ObjectKind::from_catalog(kind),
        Privilege::from_catalog(privilege),
    ) else {
        return Ok(None);
    };
    Ok(Some(GrantRecord {
        grantee: Grantee::from_catalog(grantee),
        kind,
        object: object.clone(),
        privilege,
        grantor: grantor.clone(),
        grantable: grantable == TRUE,
    }))
}

/// Hold, shared until `txn` ends, the role names grants about to be written name: each grantee
/// that is a role and each grantor (see [`claim_role_names`]). A grant names its grantor as well
/// as its grantee, and often the grantor is the session's own role, so a concurrent `DROP ROLE` or
/// rename of either name and the grant do not both commit, and no grant is left made under a name
/// no role has.
///
/// # Errors
/// `40001` while another transaction creates, drops or renames a role of one of the names;
/// propagates storage errors.
fn hold_grant_names<'a>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grants: impl IntoIterator<Item = (&'a Grantee, &'a str)>,
) -> Result<(), Error> {
    let mut names = BTreeSet::new();
    for (grantee, grantor) in grants {
        if let Grantee::Role(role) = grantee {
            names.insert(role.as_str());
        }
        names.insert(grantor);
    }
    claim_role_names(engine, txn, names, nusadb_core::engine::RowLockMode::Shared)
}

/// Record a grant. Re-granting an existing privilege replaces the row, so `WITH GRANT OPTION` on
/// a second grant upgrades the first rather than leaving two rows that disagree.
///
/// The names of its grantee and its grantor are held shared until `txn` ends (see
/// [`claim_role_names`]), so a concurrent `DROP ROLE` or rename of either name and the grant do
/// not both commit.
///
/// # Errors
/// `40001` while another transaction creates, drops or renames a role of either name; propagates
/// storage errors.
pub fn insert_grant(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grant: &GrantRecord,
) -> Result<(), Error> {
    hold_grant_names(engine, txn, [(&grant.grantee, grant.grantor.as_str())])?;
    delete_grant(
        engine,
        txn,
        &grant.grantee,
        grant.kind,
        &grant.object,
        Some(grant.privilege),
    )?;
    let cat = ensure_privilege_catalog(engine, txn)?;
    let row = [
        ast::Value::Text(grant.grantee.as_str().to_owned()),
        ast::Value::Text(grant.kind.as_str().to_owned()),
        ast::Value::Text(grant.object.clone()),
        ast::Value::Text(grant.privilege.as_str().to_owned()),
        ast::Value::Text(grant.grantor.clone()),
        ast::Value::Text(flag(grant.grantable)),
    ];
    let bytes = row::encode(&row, &PRIVILEGE_SCHEMA)?;
    engine.insert(txn, cat, &bytes)?;
    Ok(())
}

/// [`insert_grant`] for many grants at once.
///
/// The privilege catalog is read once for all of them rather than once per grant: how a statement
/// granting on every table or sequence of a schema records its rows.
///
/// # Errors
/// `40001` while another transaction creates, drops or renames a role a grant names; propagates
/// storage errors.
pub fn insert_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grants: &[GrantRecord],
) -> Result<(), Error> {
    if grants.is_empty() {
        return Ok(());
    }
    hold_grant_names(
        engine,
        txn,
        grants.iter().map(|g| (&g.grantee, g.grantor.as_str())),
    )?;
    let key = |g: &GrantRecord| {
        (
            g.grantee.as_str().to_owned(),
            g.kind.as_str().to_owned(),
            g.object.clone(),
            g.privilege.as_str().to_owned(),
        )
    };
    let mut fresh = HashMap::new();
    for grant in grants {
        fresh.insert(key(grant), grant);
    }
    let cat = ensure_privilege_catalog(engine, txn)?;
    // The stored rows each fresh grant replaces, and whether one of them carries the grant option.
    let mut stored: HashMap<_, (Vec<nusadb_core::Tid>, bool)> = HashMap::new();
    let mut scan = engine.scan(txn, cat)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [
            ast::Value::Text(g),
            ast::Value::Text(k),
            ast::Value::Text(o),
            ast::Value::Text(p),
            _,
            ast::Value::Text(grantable),
        ] = row::decode(&bytes, &PRIVILEGE_SCHEMA)?.as_slice()
        {
            let key = (g.clone(), k.clone(), o.clone(), p.clone());
            if fresh.contains_key(&key) {
                let entry = stored.entry(key).or_default();
                entry.0.push(tid);
                entry.1 |= *grantable == flag(true);
            }
        }
    }
    drop(scan);
    // Granting a privilege again without the grant option leaves a grant that has it as it is:
    // the grantee keeps the option, as with the reference.
    fresh.retain(|key, grant| {
        grant.grantable || !stored.get(key).is_some_and(|(_, grantable)| *grantable)
    });
    for (key, (tids, _)) in stored {
        if fresh.contains_key(&key) {
            for tid in tids {
                engine.delete(txn, cat, tid)?;
            }
        }
    }
    for grant in fresh.into_values() {
        let row = [
            ast::Value::Text(grant.grantee.as_str().to_owned()),
            ast::Value::Text(grant.kind.as_str().to_owned()),
            ast::Value::Text(grant.object.clone()),
            ast::Value::Text(grant.privilege.as_str().to_owned()),
            ast::Value::Text(grant.grantor.clone()),
            ast::Value::Text(flag(grant.grantable)),
        ];
        engine.insert(txn, cat, &row::encode(&row, &PRIVILEGE_SCHEMA)?)?;
    }
    Ok(())
}

/// Remove grants matching `grantee`/`kind`/`object`, and `privilege` when given (`None` removes
/// every privilege on the object). Reports how many rows went.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_grant(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grantee: &Grantee,
    kind: ObjectKind,
    object: &str,
    privilege: Option<Privilege>,
) -> Result<usize, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? else {
        return Ok(0);
    };
    let wanted = grantee.as_str();
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &PRIVILEGE_SCHEMA)?;
        if let [
            ast::Value::Text(g),
            ast::Value::Text(k),
            ast::Value::Text(o),
            ast::Value::Text(p),
            ..,
        ] = row.as_slice()
            && g == wanted
            && k == kind.as_str()
            && o == object
            && privilege.is_none_or(|want| p == want.as_str())
        {
            victims.push(tid);
        }
    }
    let count = victims.len();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(count)
}

/// Create the column-privilege catalog if absent.
fn ensure_column_privilege_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    ensure_catalog(
        engine,
        txn,
        COLUMN_PRIVILEGE_CATALOG,
        &[
            "grantee",
            "object",
            "column",
            "privilege",
            "grantor",
            "grantable",
        ],
    )
}

/// Every column-scoped grant in the catalog.
///
/// # Errors
/// Propagates storage errors.
pub fn all_column_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<ColumnGrantRecord>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, COLUMN_PRIVILEGE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &COLUMN_PRIVILEGE_SCHEMA)?;
        if let [
            ast::Value::Text(grantee),
            ast::Value::Text(object),
            ast::Value::Text(column),
            ast::Value::Text(privilege),
            ast::Value::Text(grantor),
            ast::Value::Text(grantable),
        ] = row.as_slice()
            && let Some(privilege) = Privilege::from_catalog(privilege)
        {
            out.push(ColumnGrantRecord {
                grantee: Grantee::from_catalog(grantee),
                object: object.clone(),
                column: column.clone(),
                privilege,
                grantor: grantor.clone(),
                grantable: grantable == TRUE,
            });
        }
    }
    Ok(out)
}

/// Record a column-scoped grant, replacing any existing row for the same
/// (grantee, object, column, privilege) so a re-grant upgrades rather than duplicates.
///
/// The names of its grantee and its grantor are held shared until `txn` ends (see
/// [`claim_role_names`]), so a concurrent `DROP ROLE` or rename of either name and the grant do
/// not both commit.
///
/// # Errors
/// `40001` while another transaction creates, drops or renames a role of either name; propagates
/// storage errors.
pub fn insert_column_grant(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grant: &ColumnGrantRecord,
) -> Result<(), Error> {
    hold_grant_names(engine, txn, [(&grant.grantee, grant.grantor.as_str())])?;
    delete_column_grant(
        engine,
        txn,
        &grant.grantee,
        &grant.object,
        Some(&grant.column),
        Some(grant.privilege),
    )?;
    let cat = ensure_column_privilege_catalog(engine, txn)?;
    let row = [
        ast::Value::Text(grant.grantee.as_str().to_owned()),
        ast::Value::Text(grant.object.clone()),
        ast::Value::Text(grant.column.clone()),
        ast::Value::Text(grant.privilege.as_str().to_owned()),
        ast::Value::Text(grant.grantor.clone()),
        ast::Value::Text(flag(grant.grantable)),
    ];
    let bytes = row::encode(&row, &COLUMN_PRIVILEGE_SCHEMA)?;
    engine.insert(txn, cat, &bytes)?;
    Ok(())
}

/// Remove column grants matching `grantee`/`object`, and `column`/`privilege` when given (`None`
/// widens the match). Reports how many rows went.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_column_grant(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grantee: &Grantee,
    object: &str,
    column: Option<&str>,
    privilege: Option<Privilege>,
) -> Result<usize, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, COLUMN_PRIVILEGE_CATALOG)? else {
        return Ok(0);
    };
    let wanted = grantee.as_str();
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &COLUMN_PRIVILEGE_SCHEMA)?;
        if let [
            ast::Value::Text(g),
            ast::Value::Text(o),
            ast::Value::Text(c),
            ast::Value::Text(p),
            ..,
        ] = row.as_slice()
            && g == wanted
            && o == object
            && column.is_none_or(|want| c == want)
            && privilege.is_none_or(|want| p == want.as_str())
        {
            victims.push(tid);
        }
    }
    let count = victims.len();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(count)
}

/// The stored grants on a set of objects, read in one pass.
///
/// A statement that revokes on many objects (`REVOKE ... ON ALL TABLES IN SCHEMA`) works its
/// revokes out against it, and [`GrantBook::apply`] writes them back together.
#[derive(Debug)]
pub struct GrantBook {
    /// The privilege catalog, when it exists.
    catalog: Option<nusadb_core::TableId>,
    /// The rows on each object of the set: where each is stored, the grant it holds as the
    /// statement has left it so far, and whether the statement removed or changed it.
    rows: HashMap<(ObjectKind, String), Vec<BookRow>>,
}

/// The roles a revoke reads.
///
/// They tell which roles grant by right and which hold a grant option through a role they inherit,
/// and which grants an earlier release recorded under the member who made them (see
/// [`GrantBook::abandoned`]).
#[derive(Debug)]
pub struct MemberGrantors {
    memberships: Vec<MembershipRecord>,
    roles: Vec<RoleRecord>,
    /// The roles that carry the superuser attribute themselves.
    superusers: HashSet<String>,
    /// The roles each role asked about inherits, itself included, worked out once per role.
    inherited: std::cell::RefCell<HashMap<String, Arc<BTreeSet<String>>>>,
    /// The roles each role asked about belongs to, itself included, inherited or not, worked out
    /// once per role.
    belongs: std::cell::RefCell<HashMap<String, Arc<BTreeSet<String>>>>,
}

impl MemberGrantors {
    /// Read the memberships and the roles.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn load(engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        let _latest = LatestReads::begin(engine, txn)?;
        let roles = all_roles(engine, txn)?;
        Ok(Self {
            memberships: all_memberships(engine, txn)?,
            superusers: roles
                .iter()
                .filter(|r| r.superuser)
                .map(|r| r.name.clone())
                .collect(),
            roles,
            inherited: std::cell::RefCell::default(),
            belongs: std::cell::RefCell::default(),
        })
    }

    /// The roles whose privileges `role` wields: itself and the roles it inherits, transitively.
    fn inherited(&self, role: &str) -> Arc<BTreeSet<String>> {
        let mut cache = self.inherited.borrow_mut();
        Arc::clone(cache.entry(role.to_owned()).or_insert_with(|| {
            Arc::new(effective_roles_from(&self.memberships, &self.roles, role))
        }))
    }

    /// The roles `role` belongs to, directly or through other roles, itself included, whether it
    /// inherits them or not.
    fn belongs_to(&self, role: &str) -> Arc<BTreeSet<String>> {
        let mut cache = self.belongs.borrow_mut();
        Arc::clone(
            cache
                .entry(role.to_owned())
                .or_insert_with(|| Arc::new(membership_closure_from(&self.memberships, role))),
        )
    }

    /// Whether `role` may grant on an object owned by `owner` by right, whatever grants it holds:
    /// it is the bootstrap superuser, carries the superuser attribute itself, or holds the owner's
    /// rights (it is the owner, or inherits it). Being a member of a superuser role, or of a role it
    /// does not inherit, gives no such right.
    fn grants_by_right(&self, role: &str, owner: &str) -> bool {
        role == crate::BOOTSTRAP_SUPERUSER
            || self.superusers.contains(role)
            || self.inherited(role).contains(owner)
    }
}

/// One row of a [`GrantBook`].
#[derive(Debug)]
struct BookRow {
    tid: nusadb_core::Tid,
    grant: GrantRecord,
    removed: bool,
    changed: bool,
}

impl GrantBook {
    /// Read the stored grants on `objects`, one scan of the privilege catalog for all of them.
    /// Rows naming an unknown kind or privilege are left out, as [`all_grants`] leaves them.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn load(
        engine: &dyn StorageEngine,
        txn: TxnId,
        objects: &[(ObjectKind, String)],
    ) -> Result<Self, Error> {
        let mut rows: HashMap<(ObjectKind, String), Vec<BookRow>> = objects
            .iter()
            .map(|(kind, object)| ((*kind, object.clone()), Vec::new()))
            .collect();
        let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? else {
            return Ok(Self {
                catalog: None,
                rows,
            });
        };
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            if let Some(grant) = decode_grant(&bytes)?
                && let Some(held) = rows.get_mut(&(grant.kind, grant.object.clone()))
            {
                held.push(BookRow {
                    tid,
                    grant,
                    removed: false,
                    changed: false,
                });
            }
        }
        Ok(Self {
            catalog: Some(cat.id),
            rows,
        })
    }

    /// The live rows granting `privilege` on the `kind` object `object`.
    fn live(
        &mut self,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> impl Iterator<Item = &mut BookRow> {
        self.rows
            .get_mut(&(kind, object.to_owned()))
            .into_iter()
            .flatten()
            .filter(move |r| !r.removed && r.grant.privilege == privilege)
    }

    /// Whether `grantee` holds a grant of `privilege` on the object with the grant option, as the
    /// statement has left the grants so far.
    pub fn holds_option(
        &mut self,
        grantee: &Grantee,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> bool {
        self.live(kind, object, privilege)
            .any(|r| &r.grant.grantee == grantee && r.grant.grantable)
    }

    /// The grants of `privilege` on the object that a revoke of `grantee`'s grant leaves with
    /// nothing to rest on, once the statement has removed that grant or taken its option away.
    /// `lost_option` tells whether the grant held the option until then.
    ///
    /// A grant rests on its grantor's right to grant. Some roles grant by right, whatever grants
    /// they hold: the bootstrap superuser, a role carrying the superuser attribute, and one holding
    /// the owner's rights. Any other grantor needs a grant of the privilege with the option, held
    /// by itself, by a role it inherits or by `PUBLIC`, and that grant must rest on something in
    /// turn. Which grants do is worked out from the rights outward, so grants that only rest on
    /// one another (an option passed back to its giver, or to a role or to `PUBLIC` that the giver
    /// belongs to, as every role belongs to `PUBLIC`) rest on nothing.
    ///
    /// Of the grants that rest on nothing, those the revoke reaches are returned: the grants
    /// `grantee` made and, when it lost an option, those made by a role that belongs to it, which
    /// an earlier release recorded under the member who made them; then, in the same way, the
    /// grants each of these reaches. The revoked grant itself is not among them, and neither is a
    /// grant the revoke does not reach. `CASCADE` removes what is returned, and `RESTRICT` refuses
    /// when anything is.
    ///
    /// # Errors
    /// Those of `owner`, which reads the object's owner. It is called at most once, and only when
    /// the revoke reaches a grant.
    pub fn abandoned(
        &self,
        grantee: &Grantee,
        lost_option: bool,
        (kind, object, privilege): (ObjectKind, &str, Privilege),
        owner: impl FnOnce() -> Result<String, Error>,
        roles: &MemberGrantors,
    ) -> Result<Vec<GrantRecord>, Error> {
        let Some(rows) = self.rows.get(&(kind, object.to_owned())) else {
            return Ok(Vec::new());
        };
        let grants: Vec<&GrantRecord> = rows
            .iter()
            .filter(|r| !r.removed && r.grant.privilege == privilege)
            .map(|r| &r.grant)
            .collect();
        let mut by_grantor: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, grant) in grants.iter().enumerate() {
            by_grantor
                .entry(grant.grantor.as_str())
                .or_default()
                .push(i);
        }
        // The grants made by the members of each role, built when an option lost first needs it.
        let mut by_membership: Option<HashMap<String, Vec<usize>>> = None;
        let mut owner = Some(owner);
        let mut resting: Option<Vec<bool>> = None;
        let mut reached: HashSet<usize> = HashSet::new();
        let mut abandoned = Vec::new();
        let mut frontier = vec![(grantee, lost_option)];
        while let Some((holder, lost)) = frontier.pop() {
            let mut candidates: Vec<usize> = Vec::new();
            if let Grantee::Role(name) = holder {
                candidates.extend(by_grantor.get(name.as_str()).into_iter().flatten());
            }
            if lost {
                match holder {
                    Grantee::Public => candidates.extend(0..grants.len()),
                    Grantee::Role(name) => {
                        let index = by_membership.get_or_insert_with(|| {
                            let mut index: HashMap<String, Vec<usize>> = HashMap::new();
                            for (grantor, made) in &by_grantor {
                                for role in roles.belongs_to(grantor).iter() {
                                    index.entry(role.clone()).or_default().extend(made);
                                }
                            }
                            index
                        });
                        candidates.extend(index.get(name).into_iter().flatten());
                    },
                }
            }
            for i in candidates {
                let Some(&grant) = grants.get(i) else {
                    continue;
                };
                if &grant.grantee == grantee || reached.contains(&i) {
                    continue;
                }
                if resting.is_none() {
                    let read = match owner.take() {
                        Some(read) => read()?,
                        None => String::new(),
                    };
                    resting = Some(Self::resting(&grants, &by_grantor, &read, roles));
                }
                if resting
                    .as_ref()
                    .is_some_and(|resting| resting.get(i).copied().unwrap_or(false))
                {
                    continue;
                }
                reached.insert(i);
                abandoned.push(grant.clone());
                frontier.push((&grant.grantee, grant.grantable));
            }
        }
        Ok(abandoned)
    }

    /// Which of `grants` rest on a right to grant (see [`GrantBook::abandoned`]), `by_grantor`
    /// listing each grantor's grants among them. A grantor that grants by right holds the option,
    /// as does one that inherits a role holding it through a grant that rests on a right, or any
    /// grantor once `PUBLIC` holds it so. Each grantor is taken once, so the work grows with the
    /// grants and memberships read, not with the length of a chain.
    fn resting(
        grants: &[&GrantRecord],
        by_grantor: &HashMap<&str, Vec<usize>>,
        owner: &str,
        roles: &MemberGrantors,
    ) -> Vec<bool> {
        // The grantors that inherit each role, so an option a role comes to hold reaches them.
        let mut inheritors: HashMap<String, Vec<&str>> = HashMap::new();
        let mut holding: HashSet<&str> = HashSet::new();
        let mut queue: Vec<&str> = Vec::new();
        for &grantor in by_grantor.keys() {
            for role in roles.inherited(grantor).iter() {
                inheritors.entry(role.clone()).or_default().push(grantor);
            }
            if roles.grants_by_right(grantor, owner) {
                holding.insert(grantor);
                queue.push(grantor);
            }
        }
        let mut resting = vec![false; grants.len()];
        let mut public_holds = false;
        let mut option_holders: HashSet<&str> = HashSet::new();
        while let Some(grantor) = queue.pop() {
            for &i in by_grantor.get(grantor).into_iter().flatten() {
                let (Some(rests), Some(&grant)) = (resting.get_mut(i), grants.get(i)) else {
                    continue;
                };
                *rests = true;
                if !grant.grantable {
                    continue;
                }
                let gains: Vec<&str> = match &grant.grantee {
                    Grantee::Public if !public_holds => {
                        public_holds = true;
                        by_grantor.keys().copied().collect()
                    },
                    Grantee::Role(name) if option_holders.insert(name) => {
                        inheritors.get(name.as_str()).cloned().unwrap_or_default()
                    },
                    _ => Vec::new(),
                };
                for other in gains {
                    if holding.insert(other) {
                        queue.push(other);
                    }
                }
            }
        }
        resting
    }

    /// [`delete_grant`] of one privilege, written back by [`GrantBook::apply`].
    pub fn remove(
        &mut self,
        grantee: &Grantee,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) {
        for row in self.live(kind, object, privilege) {
            if &row.grant.grantee == grantee {
                row.removed = true;
            }
        }
    }

    /// [`downgrade_grant_option`], written back by [`GrantBook::apply`].
    pub fn downgrade(
        &mut self,
        grantee: &Grantee,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) {
        for row in self.live(kind, object, privilege) {
            if &row.grant.grantee == grantee && row.grant.grantable {
                row.grant.grantable = false;
                row.changed = true;
            }
        }
    }

    /// Write the statement's revokes to the privilege catalog: removed rows are deleted, and a row
    /// that lost its grant option is stored again without it.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub fn apply(self, engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
        let Some(cat) = self.catalog else {
            return Ok(());
        };
        let mut rewritten = Vec::new();
        for row in self.rows.into_values().flatten() {
            if row.removed || row.changed {
                engine.delete(txn, cat, row.tid)?;
            }
            if row.changed && !row.removed {
                rewritten.push(row.grant);
            }
        }
        for grant in rewritten {
            let row = [
                ast::Value::Text(grant.grantee.as_str().to_owned()),
                ast::Value::Text(grant.kind.as_str().to_owned()),
                ast::Value::Text(grant.object.clone()),
                ast::Value::Text(grant.privilege.as_str().to_owned()),
                ast::Value::Text(grant.grantor.clone()),
                ast::Value::Text(flag(grant.grantable)),
            ];
            engine.insert(txn, cat, &row::encode(&row, &PRIVILEGE_SCHEMA)?)?;
        }
        Ok(())
    }
}

/// Drop the grant option on a grant while keeping the privilege — `REVOKE GRANT OPTION FOR`.
///
/// # Errors
/// Propagates storage errors.
pub fn downgrade_grant_option(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grantee: &Grantee,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
) -> Result<bool, Error> {
    let existing = all_grants(engine, txn)?.into_iter().find(|g| {
        &g.grantee == grantee && g.kind == kind && g.object == object && g.privilege == privilege
    });
    let Some(mut record) = existing else {
        return Ok(false);
    };
    if !record.grantable {
        return Ok(false);
    }
    record.grantable = false;
    insert_grant(engine, txn, &record)?;
    Ok(true)
}

// === Built-in grants =======================================================

/// Whether `privilege` on `object` is held by `PUBLIC` out of the box, without a catalog row.
///
/// The fixed ones: `CREATE` on the `public` schema, so that every role can create tables in the
/// default namespace as it always could, and `EXECUTE` on every function and procedure, so that
/// every role can call a routine as it always could. Each stays in force until an operator revokes
/// it from `PUBLIC` (`REVOKE CREATE ON SCHEMA public FROM PUBLIC`, `REVOKE EXECUTE ON FUNCTION f
/// FROM PUBLIC`), which [`set_builtin_grant_revoked`] records. An explicit
/// `GRANT ... TO PUBLIC` afterwards brings it back as an ordinary catalog row. A sequence with no
/// recorded owner has built-in grants too, which [`ResolvedSession::has_privilege`] answers from the
/// owner catalog.
#[must_use]
pub fn is_builtin_public_grant(kind: ObjectKind, object: &str, privilege: Privilege) -> bool {
    (kind == ObjectKind::Schema
        && privilege == Privilege::Create
        && object == nusadb_core::PUBLIC_SCHEMA)
        || (matches!(kind, ObjectKind::Function | ObjectKind::Procedure)
            && privilege == Privilege::Execute)
}

/// Set up the `public` schema of a database that holds nothing yet, as a server does when it
/// creates one; a database holding anything is left as it is and `Ok(false)` returned.
///
/// "Nothing" means no table (the access catalogs are tables too) and no schema but `public`: every
/// database a server has opened before holds at least the catalogs that open records, so an
/// existing database keeps its grants. With `revoke_public_create`, `PUBLIC` starts without
/// `CREATE` on `public`, recorded exactly as `REVOKE CREATE ON SCHEMA public FROM PUBLIC` records
/// it. `public_owner`, unless it is the bootstrap superuser, is recorded as the owner of `public`,
/// which gives it `CREATE` there and the right to grant it. Both are written in one transaction,
/// so a failure leaves the database empty and the next call does the same work again.
///
/// # Errors
/// Propagates storage errors.
pub fn settle_new_database(
    engine: &dyn StorageEngine,
    revoke_public_create: bool,
    public_owner: Option<&str>,
) -> Result<bool, Error> {
    let public_owner = public_owner.filter(|owner| *owner != crate::BOOTSTRAP_SUPERUSER);
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let settled = (|| {
        let holds_schema = engine
            .list_schemas()?
            .iter()
            .any(|(_, name)| name != nusadb_core::PUBLIC_SCHEMA);
        if holds_schema || !engine.list_tables_qualified_as_of(txn)?.is_empty() {
            return Ok(false);
        }
        if revoke_public_create {
            set_builtin_grant_revoked(
                engine,
                txn,
                ObjectKind::Schema,
                nusadb_core::PUBLIC_SCHEMA,
                Privilege::Create,
                true,
            )?;
        }
        if let Some(owner) = public_owner {
            set_owner(
                engine,
                txn,
                ObjectKind::Schema,
                nusadb_core::PUBLIC_SCHEMA,
                owner,
            )?;
        }
        Ok::<_, Error>(true)
    })();
    match settled {
        Ok(true) => {
            crate::executor::deferred::commit(engine, txn)?;
            Ok(true)
        },
        Ok(false) => {
            crate::executor::deferred::rollback(engine, txn)?;
            Ok(false)
        },
        Err(e) => {
            let _ = crate::executor::deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

/// Whether `privilege` on the `kind` object `object`, whose recorded owner `owner` reads, is a
/// built-in `PUBLIC` grant of a sequence from before sequences recorded owners.
///
/// Every role could use such a sequence, and the tables that draw from it depend on that, so it
/// stays open until an operator revokes the grant from `PUBLIC`. Which sequences those are is
/// recorded once, when this build first opens the database ([`record_legacy_sequences`]): a sequence
/// created since has an owner row written with it, and starts with no grants at all, even for a
/// statement whose snapshot cannot see that row yet. Without the record, no sequence counts: one
/// with no owner row is then left to superusers, whatever left it so.
fn unowned_sequence_grant(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
    owner: impl FnOnce() -> Result<Option<String>, Error>,
) -> Result<bool, Error> {
    Ok(kind == ObjectKind::Sequence
        && privilege.applies_to(kind)
        && owner()?.is_none()
        && is_legacy_sequence(engine, txn, object)?)
}

/// Whether `name` is a sequence recorded as predating owner records. Read as last committed, since
/// the record is written once and may be newer than `txn`'s snapshot.
///
/// Only a name the record holds counts. While there is no record (it could not be written, say),
/// no sequence does: a sequence with no owner row is then left to superusers rather than opened to
/// every role.
///
/// # Errors
/// Propagates storage errors.
pub fn is_legacy_sequence(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<bool, Error> {
    let _latest = LatestReads::begin(engine, txn)?;
    let Some(list) = LegacyList::find(engine, txn)? else {
        return Ok(false);
    };
    Ok(!list.rows_naming(engine, txn, name)?.is_empty())
}

/// [`LEGACY_SEQUENCE_CATALOG`], with its name index when it has one (a record written by an earlier
/// build of this release has none, and is read by a scan).
struct LegacyList {
    table: nusadb_core::TableId,
    index: Option<nusadb_core::IndexId>,
}

impl LegacyList {
    fn find(engine: &dyn StorageEngine, txn: TxnId) -> Result<Option<Self>, Error> {
        let Some(table) = engine.lookup_table_as_of(txn, LEGACY_SEQUENCE_CATALOG)? else {
            return Ok(None);
        };
        // The index is the one over the name alone, whatever it is called: the record takes another
        // name when an index of an earlier release already holds the usual one.
        let index = match engine
            .list_indexes_as_of(txn, table.id)?
            .into_iter()
            .find(|i| {
                i.columns == ["name"]
                    && i.key_exprs.is_empty()
                    && i.predicate.is_none()
                    && i.kind == nusadb_core::engine::IndexKind::BTree
            }) {
            Some(def) => engine.lookup_table_index(def.table, &def.name)?,
            None => None,
        };
        Ok(Some(Self {
            table: table.id,
            index,
        }))
    }

    /// Create the list with its index, named [`LEGACY_SEQUENCE_INDEX`] or, when an index holds that
    /// name already, the first free one with a number appended.
    fn create(engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        let table = ensure_catalog(engine, txn, LEGACY_SEQUENCE_CATALOG, &["name"])?;
        let mut name = LEGACY_SEQUENCE_INDEX.to_owned();
        let mut suffix = 0u32;
        while engine.lookup_index(&name)?.is_some() {
            suffix += 1;
            name = format!("{LEGACY_SEQUENCE_INDEX}{suffix}");
        }
        let def = nusadb_core::engine::IndexDef {
            name,
            table,
            columns: vec!["name".to_owned()],
            key_exprs: Vec::new(),
            predicate: None,
            include: Vec::new(),
            kind: nusadb_core::engine::IndexKind::BTree,
            unique: false,
        };
        let index = match engine.create_index(txn, &def) {
            Ok(id) => Some(id),
            // An engine without secondary indexes (the in-memory test double) is read by a scan.
            Err(nusadb_core::Error::Io(e)) if e.kind() == std::io::ErrorKind::Unsupported => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self { table, index })
    }

    /// The addresses of the rows naming `name`.
    fn rows_naming(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        name: &str,
    ) -> Result<Vec<nusadb_core::Tid>, Error> {
        let mut scan = match self.index {
            Some(index) => {
                let key = name_key(name)?;
                engine.index_scan(
                    txn,
                    index,
                    std::ops::Bound::Included(key.clone()),
                    std::ops::Bound::Included(key),
                )?
            },
            None => engine.scan(txn, self.table)?,
        };
        let mut out = Vec::new();
        while let Some((tid, bytes)) = scan.try_next()? {
            if !may_name(&bytes, name) {
                continue;
            }
            let row = row::decode(&bytes, &LEGACY_SEQUENCE_SCHEMA)?;
            if matches!(row.as_slice(), [ast::Value::Text(n)] if n == name) {
                out.push(tid);
            }
        }
        Ok(out)
    }

    /// Add a row naming `name`, maintaining the index.
    fn insert(&self, engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<(), Error> {
        let row = [ast::Value::Text(name.to_owned())];
        let tid = engine.insert(
            txn,
            self.table,
            &row::encode(&row, &LEGACY_SEQUENCE_SCHEMA)?,
        )?;
        if let Some(index) = self.index {
            engine.index_insert(txn, index, &name_key(name)?, tid)?;
        }
        Ok(())
    }
}

/// The index key of a name in [`LEGACY_SEQUENCE_CATALOG`].
fn name_key(name: &str) -> Result<Vec<u8>, Error> {
    crate::executor::catalog_index_key(&[ast::Value::Text(name.to_owned())])
}

/// Whether the record of legacy sequences exists. A lookup by name, whatever the snapshot.
///
/// # Errors
/// Propagates storage errors.
pub fn legacy_sequences_recorded(engine: &dyn StorageEngine) -> Result<bool, Error> {
    Ok(engine.lookup_table(LEGACY_SEQUENCE_CATALOG)?.is_some())
}

/// Record `names` as the sequences that predate owner records, and the record as complete.
///
/// # Errors
/// Propagates storage errors.
pub fn record_legacy_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    names: &[String],
) -> Result<(), Error> {
    let list = LegacyList::create(engine, txn)?;
    for name in names
        .iter()
        .map(String::as_str)
        .chain([LEGACY_SEQUENCE_MARKER])
    {
        list.insert(engine, txn, name)?;
    }
    Ok(())
}

/// Every name the record of legacy sequences holds, or `None` while there is no record.
///
/// # Errors
/// Propagates storage errors.
pub fn legacy_sequence_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<std::collections::HashSet<String>>, Error> {
    let Some(list) = LegacyList::find(engine, txn)? else {
        return Ok(None);
    };
    let mut names = std::collections::HashSet::new();
    let mut scan = engine.scan(txn, list.table)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(name)] = row::decode(&bytes, &LEGACY_SEQUENCE_SCHEMA)?.as_slice() {
            names.insert(name.clone());
        }
    }
    Ok(Some(names))
}

/// Add `names` to the record of legacy sequences, which must exist.
///
/// # Errors
/// Propagates storage errors.
pub fn add_legacy_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    names: &[String],
) -> Result<(), Error> {
    let Some(list) = LegacyList::find(engine, txn)? else {
        return Ok(());
    };
    for name in names {
        list.insert(engine, txn, name)?;
    }
    Ok(())
}

/// Forget that the dropped sequence `name` predated owner records, so a sequence created later
/// under the name does not inherit it.
///
/// # Errors
/// Propagates storage errors.
pub fn forget_legacy_sequence(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<(), Error> {
    let Some(list) = LegacyList::find(engine, txn)? else {
        return Ok(());
    };
    for tid in list.rows_naming(engine, txn, name)? {
        engine.delete(txn, list.table, tid)?;
    }
    Ok(())
}

/// The names of every sequence the owner catalog records an owner for.
///
/// # Errors
/// Propagates storage errors.
pub fn owned_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<std::collections::HashSet<String>, Error> {
    let mut out = std::collections::HashSet::new();
    let Some(cat) = engine.lookup_table_as_of(txn, OWNER_CATALOG)? else {
        return Ok(out);
    };
    let kind = ObjectKind::Sequence.as_str();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if !may_name(&bytes, kind) {
            continue;
        }
        if let [ast::Value::Text(k), ast::Value::Text(o), _] =
            row::decode(&bytes, &OWNER_SCHEMA)?.as_slice()
            && k == kind
        {
            out.insert(o.clone());
        }
    }
    Ok(out)
}

/// Whether the built-in `PUBLIC` grant of `privilege` on `object` has been revoked.
///
/// The marker is kept when the object is dropped, so a `public` schema that is dropped and created
/// again does not quietly hand `CREATE` back to every role.
///
/// # Errors
/// Propagates storage errors.
pub fn builtin_grant_revoked(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, REVOKED_DEFAULT_CATALOG)? else {
        return Ok(false);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &REVOKED_DEFAULT_SCHEMA)?;
        if let [
            ast::Value::Text(k),
            ast::Value::Text(o),
            ast::Value::Text(p),
        ] = row.as_slice()
            && k == kind.as_str()
            && o == object
            && p == privilege.as_str()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Record (`revoked = true`) or clear the revocation of a built-in `PUBLIC` grant. A call for a
/// privilege that is not built in does nothing.
///
/// # Errors
/// Propagates storage errors.
pub fn set_builtin_grant_revoked(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
    revoked: bool,
) -> Result<(), Error> {
    if !is_builtin_public_grant(kind, object, privilege)
        && !unowned_sequence_grant(engine, txn, kind, object, privilege, || {
            recorded_owner(engine, txn, kind, object)
        })?
    {
        return Ok(());
    }
    clear_revoked_defaults(engine, txn, kind, object, Some(privilege))?;
    if revoked {
        let cat = ensure_catalog(
            engine,
            txn,
            REVOKED_DEFAULT_CATALOG,
            &["kind", "object", "privilege"],
        )?;
        let row = [
            ast::Value::Text(kind.as_str().to_owned()),
            ast::Value::Text(object.to_owned()),
            ast::Value::Text(privilege.as_str().to_owned()),
        ];
        let bytes = row::encode(&row, &REVOKED_DEFAULT_SCHEMA)?;
        engine.insert(txn, cat, &bytes)?;
    }
    Ok(())
}

/// Remove revocation markers for an object, limited to `privilege` when given.
fn clear_revoked_defaults(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    privilege: Option<Privilege>,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, REVOKED_DEFAULT_CATALOG)? else {
        return Ok(());
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &REVOKED_DEFAULT_SCHEMA)?;
        if let [
            ast::Value::Text(k),
            ast::Value::Text(o),
            ast::Value::Text(p),
        ] = row.as_slice()
            && k == kind.as_str()
            && o == object
            && privilege.is_none_or(|want| p == want.as_str())
        {
            victims.push(tid);
        }
    }
    drop(scan);
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(())
}

/// Remove every grant on an object, used when the object is dropped, so a later object reusing
/// the name does not inherit the old one's permissions.
///
/// The object's grants are claimed first ([`claim_grants`]) and then read as last committed plus
/// this transaction's own, whatever its snapshot: a grant still being made in another transaction
/// refuses the drop, and one committed after the snapshot is removed with the rest.
///
/// # Errors
/// `40001` while another transaction is changing the object's grants; propagates storage errors.
pub fn delete_grants_on(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<(), Error> {
    claim_grants(engine, txn, [(kind, object)])?;
    let _latest = LatestReads::begin(engine, txn)?;
    delete_grants_matching(engine, txn, kind, Some(object), |o| o == object)
}

/// Remove every grant on each of the `kind` objects named in `objects`, in one pass over each
/// privilege catalog.
///
/// How a statement dropping many objects at once removes them. Each object's grants are claimed
/// and read as last committed, as [`delete_grants_on`] does.
///
/// # Errors
/// `40001` while another transaction is changing the grants on one of them; propagates storage
/// errors.
pub fn delete_grants_on_each(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    objects: &HashSet<String, impl std::hash::BuildHasher>,
) -> Result<(), Error> {
    claim_grants(engine, txn, objects.iter().map(|o| (kind, o.as_str())))?;
    let _latest = LatestReads::begin(engine, txn)?;
    delete_grants_matching(engine, txn, kind, None, |o| objects.contains(o))
}

/// Remove the grants filed under `object`, which a new object is about to take.
///
/// Called by every statement that creates an object, or renames one into a name, once the name is
/// known to be free and before it records the owner, which replaces any owner row under the name
/// the same way. Rows found there were left behind by an object of the name that is gone (an
/// earlier release could leave them), and must not pass to the new object.
///
/// # Errors
/// `40001` while another transaction is changing the grants filed under the name; propagates
/// storage errors.
pub fn forget_grants_left_under(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<(), Error> {
    claim_grants(engine, txn, [(kind, object)])?;
    let _latest = LatestReads::begin(engine, txn)?;
    delete_grants_matching(engine, txn, kind, Some(object), |o| o == object)
}

/// The key-lock namespace in which the statements that create, drop or add a membership to one
/// role name meet. No table is ever given this id, so these locks share nothing with a real table's.
const ROLE_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 106);

/// Hold each of the role names `names` for `txn` until it ends, shared or exclusive.
///
/// A statement that adds a membership holds the names of both its sides shared, so such statements
/// run side by side, and one that creates or drops a role holds its name exclusive. Another
/// transaction that drops one of the roles a membership names, or adds a membership naming a role
/// being dropped, is then refused (`40001`, the engine does not wait), so no membership outlives a
/// role dropped while it was being granted, and none is left for a later role of that name to take.
///
/// # Errors
/// `40001` while another transaction holds one of the names in a conflicting mode; propagates
/// storage errors.
pub fn claim_role_names<'a>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    names: impl IntoIterator<Item = &'a str>,
    mode: nusadb_core::engine::RowLockMode,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    for name in names {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut hasher);
        engine.lock_key(txn, ROLE_LOCK_SPACE, hasher.finish(), mode)?;
    }
    Ok(())
}

/// Whether a role named `name` exists as last committed (or written by `txn`): the bootstrap
/// superuser always does, any other name when the role catalog holds it.
///
/// # Errors
/// Propagates storage errors.
pub fn role_exists(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<bool, Error> {
    Ok(name == crate::BOOTSTRAP_SUPERUSER || lookup_role(engine, txn, name)?.is_some())
}

/// Reads the recorded owner of every database on the server, as `(database, owner)` pairs.
///
/// A database with no recorded owner is left out. A server that runs several databases records
/// their owners outside any one database's catalog, so it hands its statements this reader.
pub type DatabaseOwners = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

thread_local! {
    /// The reader of database owners for the statement running on this thread, if its server has
    /// any (see [`database_owners_scope`]).
    static DATABASE_OWNERS: std::cell::RefCell<Option<DatabaseOwners>> =
        const { std::cell::RefCell::new(None) };
}

/// Make `owners` the reader of database owners for the statements this thread runs until the
/// returned guard is dropped, which restores the previous one.
///
/// A statement that drops or renames a role reads the owners through it after it holds the names,
/// so it can refuse to drop, move or take a name a database is recorded under. A thread with no
/// reader (an engine with no server around it) has no recorded database owners.
#[must_use]
pub fn database_owners_scope(owners: DatabaseOwners) -> DatabaseOwnersGuard {
    let previous = DATABASE_OWNERS.with(|cell| cell.borrow_mut().replace(owners));
    DatabaseOwnersGuard { previous }
}

/// Restores the previous reader of database owners when dropped (see [`database_owners_scope`]).
pub struct DatabaseOwnersGuard {
    previous: Option<DatabaseOwners>,
}

impl std::fmt::Debug for DatabaseOwnersGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseOwnersGuard")
            .finish_non_exhaustive()
    }
}

impl Drop for DatabaseOwnersGuard {
    fn drop(&mut self) {
        DATABASE_OWNERS.with(|cell| *cell.borrow_mut() = self.previous.take());
    }
}

/// The first database, by name, whose recorded owner is `role`, read now through the reader of
/// [`database_owners_scope`]; `None` when there is none or no reader.
#[must_use]
pub fn database_owned_by(role: &str) -> Option<String> {
    let owners = DATABASE_OWNERS.with(|cell| cell.borrow().clone())?;
    owners()
        .into_iter()
        .filter(|(_, owner)| owner == role)
        .map(|(database, _)| database)
        .min()
}

/// The key-lock namespace in which the statements changing one object's grants meet. No table is
/// ever given this id (ids are allocated upward from 1), so these locks share nothing with a real
/// table's.
const GRANT_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 103);

/// Hold the grants on each of `targets` for `txn` until it ends.
///
/// `GRANT` and `REVOKE` take them, and so does every statement that drops or renames an object or
/// creates one under a name. Another transaction doing any of these on one of the objects meanwhile is refused (`40001`, the
/// engine does not wait), as the reference refuses the later of two concurrent changes to an
/// object's grants: a grant made through a grant option and the revoke of that option never both
/// land, and a grant never lands on an object being dropped, where a later object of its name
/// would take it.
///
/// # Errors
/// `40001` while another transaction holds one of them; propagates storage errors.
pub fn claim_grants<'a>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    targets: impl IntoIterator<Item = (ObjectKind, &'a str)>,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    for (kind, object) in targets {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (kind.as_str(), object).hash(&mut hasher);
        engine.lock_key(
            txn,
            GRANT_LOCK_SPACE,
            hasher.finish(),
            nusadb_core::engine::RowLockMode::Exclusive,
        )?;
    }
    Ok(())
}

/// [`delete_grants_where`], skipping without decoding a row that cannot hold `needle` when given.
fn delete_grants_matching(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    needle: Option<&str>,
    pick: impl Fn(&str) -> bool,
) -> Result<(), Error> {
    let skip = |bytes: &[u8]| needle.is_some_and(|needle| !may_name(bytes, needle));
    if let Some(cat) = engine.lookup_table_as_of(txn, PRIVILEGE_CATALOG)? {
        let mut victims = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            if skip(&bytes) {
                continue;
            }
            let row = row::decode(&bytes, &PRIVILEGE_SCHEMA)?;
            if matches!((row.get(1), row.get(2)),
                (Some(ast::Value::Text(k)), Some(ast::Value::Text(o)))
                    if k == kind.as_str() && pick(o))
            {
                victims.push(tid);
            }
        }
        drop(scan);
        for tid in victims {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    // A table's column-level grants go with its table-wide ones: left behind, a later table that
    // reused the name would inherit them. Checked on its own so a table that only ever had
    // column grants is cleaned too.
    if kind == ObjectKind::Table
        && let Some(cat) = engine.lookup_table_as_of(txn, COLUMN_PRIVILEGE_CATALOG)?
    {
        let mut victims = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            if skip(&bytes) {
                continue;
            }
            let row = row::decode(&bytes, &COLUMN_PRIVILEGE_SCHEMA)?;
            if matches!(row.get(1), Some(ast::Value::Text(o)) if pick(o)) {
                victims.push(tid);
            }
        }
        drop(scan);
        for tid in victims {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    Ok(())
}

/// Move the column grants on `object`'s column `from` to `to`, or remove them when `to` is `None`.
///
/// A renamed column passes its new name, a dropped one `None`. Left in place, a later column taking
/// the old name would inherit them, and a renamed column would lose them.
///
/// # Errors
/// Propagates storage errors.
pub fn move_column_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    object: &str,
    from: &str,
    to: Option<&str>,
) -> Result<(), Error> {
    let moving: Vec<ColumnGrantRecord> = all_column_grants(engine, txn)?
        .into_iter()
        .filter(|g| g.object == object && g.column == from)
        .collect();
    for record in &moving {
        delete_column_grant(
            engine,
            txn,
            &record.grantee,
            object,
            Some(from),
            Some(record.privilege),
        )?;
    }
    if let Some(to) = to {
        for mut record in moving {
            to.clone_into(&mut record.column);
            insert_column_grant(engine, txn, &record)?;
        }
    }
    Ok(())
}

/// Move an object's grants to a new name, so `ALTER ... RENAME` does not quietly drop permissions.
///
/// # Errors
/// Propagates storage errors.
fn rename_object_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    from: &str,
    to: &str,
) -> Result<(), Error> {
    // The grants as last committed: the caller holds them, so none is changing meanwhile.
    let _latest = LatestReads::begin(engine, txn)?;
    let moving: Vec<GrantRecord> = all_grants(engine, txn)?
        .into_iter()
        .filter(|g| g.kind == kind && g.object == from)
        .collect();
    // Column-level grants key by the same `schema.table` name and move with it; only a table has
    // them, and `delete_grants_on` removes them together with the table-wide rows.
    let moving_columns: Vec<ColumnGrantRecord> = if kind == ObjectKind::Table {
        all_column_grants(engine, txn)?
            .into_iter()
            .filter(|g| g.object == from)
            .collect()
    } else {
        Vec::new()
    };
    if moving.is_empty() && moving_columns.is_empty() {
        return Ok(());
    }
    delete_grants_on(engine, txn, kind, from)?;
    for mut record in moving {
        to.clone_into(&mut record.object);
        insert_grant(engine, txn, &record)?;
    }
    for mut record in moving_columns {
        to.clone_into(&mut record.object);
        insert_column_grant(engine, txn, &record)?;
    }
    Ok(())
}

/// Give the object a new owner: record `to` as its owner and credit `to` with the grants the
/// previous owner `from` made on it, table-wide and on columns, as if `to` had made them.
///
/// # Errors
/// Propagates storage errors.
pub fn change_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    from: &str,
    to: &str,
) -> Result<(), Error> {
    set_owner(engine, txn, kind, object, to)?;
    let moving: Vec<GrantRecord> = all_grants(engine, txn)?
        .into_iter()
        .filter(|g| g.kind == kind && g.object == object && g.grantor == from)
        .collect();
    for mut record in moving {
        to.clone_into(&mut record.grantor);
        insert_grant(engine, txn, &record)?;
    }
    if kind != ObjectKind::Table {
        return Ok(());
    }
    let moving: Vec<ColumnGrantRecord> = all_column_grants(engine, txn)?
        .into_iter()
        .filter(|g| g.object == object && g.grantor == from)
        .collect();
    for mut record in moving {
        to.clone_into(&mut record.grantor);
        insert_column_grant(engine, txn, &record)?;
    }
    Ok(())
}

/// Turn the built-in `PUBLIC` grants of a sequence an earlier release created into ordinary grants.
///
/// They are made by `grantor`, and the sequence no longer counts as predating owner records: once
/// it has an owner, these grants are what keeps it open, and its owner may revoke them.
///
/// # Errors
/// Propagates storage errors.
pub fn adopt_legacy_sequence(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    grantor: &str,
) -> Result<(), Error> {
    let kind = ObjectKind::Sequence;
    if recorded_owner(engine, txn, kind, name)?.is_some() || !is_legacy_sequence(engine, txn, name)?
    {
        return Ok(());
    }
    for privilege in Privilege::all_for(kind) {
        if builtin_grant_revoked(engine, txn, kind, name, privilege)? {
            continue;
        }
        insert_grant(
            engine,
            txn,
            &GrantRecord {
                grantee: Grantee::Public,
                kind,
                object: name.to_owned(),
                privilege,
                grantor: grantor.to_owned(),
                grantable: false,
            },
        )?;
    }
    clear_revoked_defaults(engine, txn, kind, name, None)?;
    forget_legacy_sequence(engine, txn, name)
}

/// The privileges that name the role `name`, as its grantee or its grantor, read as `txn` reads.
///
/// One `(kind, object)` for each table-wide row (`None` for a kind this build does not know) and
/// one `(table, column)` for each column row. `DROP ROLE` refuses while any of them is on an object
/// that still exists.
///
/// # Errors
/// Propagates storage errors.
#[allow(
    clippy::type_complexity,
    reason = "the table-wide and the column rows, each as the names a refusal lists"
)]
pub fn grants_naming_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<(Vec<(Option<ObjectKind>, String)>, Vec<(String, String)>), Error> {
    let mut objects = Vec::new();
    for row in rows_naming_role(
        engine,
        txn,
        PRIVILEGE_CATALOG,
        &PRIVILEGE_SCHEMA,
        name,
        true,
    )? {
        if let (Some(ast::Value::Text(kind)), Some(ast::Value::Text(object))) =
            (row.get(1), row.get(2))
        {
            objects.push((ObjectKind::from_catalog(kind), object.clone()));
        }
    }
    let mut columns = Vec::new();
    for row in rows_naming_role(
        engine,
        txn,
        COLUMN_PRIVILEGE_CATALOG,
        &COLUMN_PRIVILEGE_SCHEMA,
        name,
        true,
    )? {
        if let (Some(ast::Value::Text(object)), Some(ast::Value::Text(column))) =
            (row.get(1), row.get(2))
        {
            columns.push((object.clone(), column.clone()));
        }
    }
    Ok((objects, columns))
}

/// The decoded rows of the privilege catalog `catalog` (laid out as `schema`, grantee first and
/// grantor fifth) whose grantee is `name`, or whose grantor is when `as_grantor`.
fn rows_naming_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    schema: &[ColumnType],
    name: &str,
    as_grantor: bool,
) -> Result<Vec<Vec<ast::Value>>, Error> {
    Ok(
        tids_naming_role(engine, txn, catalog, schema, name, as_grantor)?
            .into_iter()
            .map(|(_, row)| row)
            .collect(),
    )
}

/// [`rows_naming_role`] with each row's id.
fn tids_naming_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    schema: &[ColumnType],
    name: &str,
    as_grantor: bool,
) -> Result<Vec<(nusadb_core::engine::Tid, Vec<ast::Value>)>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !may_name(&bytes, name) {
            continue;
        }
        let row = row::decode(&bytes, schema)?;
        let named = |at: usize| matches!(row.get(at), Some(ast::Value::Text(n)) if n == name);
        if named(0) || (as_grantor && named(4)) {
            found.push((tid, row));
        }
    }
    Ok(found)
}

/// Remove every grant, table-wide or on columns, that names `name` as its grantee, or as its
/// grantee or its grantor when `as_grantor`.
///
/// `DROP ROLE` calls it with `as_grantor` once it has found that none of these grants is on an
/// object that still exists, so what it removes is left over from objects already gone. `CREATE
/// ROLE`, and a rename into a name, call it without: a grant held under a name no role has was left
/// behind by a role of that name that is gone, and must not pass to the new one. A grant made
/// under such a name stays, since a session that logged in without a role of its own makes grants
/// under its login name.
///
/// # Errors
/// Propagates storage errors.
pub fn delete_grants_naming_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    as_grantor: bool,
) -> Result<(), Error> {
    for (catalog, schema) in [
        (PRIVILEGE_CATALOG, &PRIVILEGE_SCHEMA[..]),
        (COLUMN_PRIVILEGE_CATALOG, &COLUMN_PRIVILEGE_SCHEMA[..]),
    ] {
        let victims = tids_naming_role(engine, txn, catalog, schema, name, as_grantor)?;
        if victims.is_empty() {
            continue;
        }
        let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
            continue;
        };
        for (tid, _) in victims {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    Ok(())
}

/// The grants `grantee` made on an object using its grant option — what `REVOKE ... CASCADE`
/// removes and what `RESTRICT` refuses over.
///
/// # Errors
/// Propagates storage errors.
pub fn dependent_grants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    grantor: &Grantee,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
) -> Result<Vec<GrantRecord>, Error> {
    let grantor = grantor.as_str();
    Ok(all_grants(engine, txn)?
        .into_iter()
        .filter(|g| {
            g.grantor == grantor
                && g.kind == kind
                && g.object == object
                && g.privilege == privilege
                && g.grantee.as_str() != grantor
        })
        .collect())
}

// === The decision =========================================================

/// A session's identity, as far as access control is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// The role the session runs as — the login role, or whatever `SET ROLE` switched to.
    pub role: String,
    /// Whether that role bypasses every check.
    pub superuser: bool,
}

/// Resolve who a session is: its role and whether that role is a superuser.
///
/// The bootstrap superuser is a superuser even without a catalog row, so a fresh installation is
/// administrable before any role exists.
///
/// # Errors
/// Propagates storage errors.
pub fn principal(engine: &dyn StorageEngine, txn: TxnId, user: &str) -> Result<Principal, Error> {
    // Whether the session is a superuser is derived from the same role/membership catalogs as its
    // effective roles, so [`resolve_session`] computes both in one scan pass.
    let (_effective, superuser) = resolve_session(engine, txn, user)?;
    Ok(Principal {
        role: user.to_owned(),
        superuser,
    })
}

/// Whether `user` may exercise `privilege` on an object.
///
/// The three ways to yes are listed in the module documentation. This is the single funnel every
/// enforcement site goes through, so there is one place to audit rather than one per statement.
///
/// # Errors
/// Propagates storage errors.
pub fn has_privilege(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
) -> Result<bool, Error> {
    ResolvedSession::resolve(engine, txn, user)?.has_privilege(engine, txn, kind, object, privilege)
}

/// Whether `user` may access `column` of table `object` with `privilege` (table-wide grant, column
/// grant, ownership, or superuser).
///
/// # Errors
/// Propagates storage errors.
pub fn has_column_privilege(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    object: &str,
    column: &str,
    privilege: Privilege,
) -> Result<bool, Error> {
    ResolvedSession::resolve(engine, txn, user)?
        .has_column_privilege(engine, txn, object, column, privilege)
}

/// Whether `user` may access at least one column of table `object` with `privilege` — the
/// bring-into-scope gate for a column-restricted table.
///
/// # Errors
/// Propagates storage errors.
pub fn has_any_column_privilege(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    object: &str,
    privilege: Privilege,
) -> Result<bool, Error> {
    ResolvedSession::resolve(engine, txn, user)?
        .has_any_column_privilege(engine, txn, object, privilege)
}

/// Whether `user` may *pass on* `privilege` — needed to run a `GRANT`.
///
/// An owner may always grant on what it owns; anyone else needs a grant that carries the grant
/// option. This is deliberately stricter than [`has_privilege`]: holding a privilege is not the
/// same as being allowed to hand it out.
///
/// # Errors
/// Propagates storage errors.
pub fn may_grant(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    kind: ObjectKind,
    object: &str,
    privilege: Privilege,
) -> Result<bool, Error> {
    ResolvedSession::resolve(engine, txn, user)?.may_grant(engine, txn, kind, object, privilege)
}

/// Whether `user` effectively owns an object — directly, or through a role it inherits.
///
/// # Errors
/// Propagates storage errors.
pub fn owns_object(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    kind: ObjectKind,
    object: &str,
) -> Result<bool, Error> {
    ResolvedSession::resolve(engine, txn, user)?.owns_object(engine, txn, kind, object)
}

/// Whether `user` may `SET ROLE` into `role`.
///
/// True for a superuser, or for a member of `role` (directly or transitively), **regardless of
/// `INHERIT`**. `SET ROLE` is exactly how a `NOINHERIT` role uses a membership it does not wield
/// automatically, so eligibility follows the full membership closure, not the inherit-gated
/// effective set.
///
/// # Errors
/// Propagates storage errors.
pub fn may_assume_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    role: &str,
) -> Result<bool, Error> {
    Ok(ResolvedSession::resolve(engine, txn, user)?.may_assume_role(role))
}

/// Whether `user` may create roles — a superuser, or a role holding `CREATEROLE`.
///
/// # Errors
/// Propagates storage errors.
pub fn may_create_role(engine: &dyn StorageEngine, txn: TxnId, user: &str) -> Result<bool, Error> {
    let (effective, superuser) = resolve_session(engine, txn, user)?;
    if superuser {
        return Ok(true);
    }
    Ok(all_roles(engine, txn)?
        .into_iter()
        .any(|r| r.create_role && effective.contains(&r.name)))
}

/// Whether `user` may create a database or a schema — a superuser, or a role holding `CREATEDB`.
///
/// A schema is a namespace, so minting one is gated by the same attribute that gates minting a
/// database rather than left open to every login role. A role without it is refused.
///
/// # Errors
/// Propagates storage errors.
pub fn may_create_database(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
) -> Result<bool, Error> {
    let (effective, superuser) = resolve_session(engine, txn, user)?;
    if superuser {
        return Ok(true);
    }
    Ok(all_roles(engine, txn)?
        .into_iter()
        .any(|r| r.create_db && effective.contains(&r.name)))
}

/// The attributes `role` holds itself, as `(superuser, createdb)`.
///
/// These decide a statement on a whole database (`CREATE`, `DROP` and `ALTER DATABASE`). Unlike
/// [`may_create_database`], no membership lends either one: such a statement acts beyond the
/// database whose catalog records the membership. The bootstrap superuser holds both, and a name
/// with no role row neither.
///
/// # Errors
/// Propagates storage errors.
pub fn database_attributes(
    engine: &dyn StorageEngine,
    txn: TxnId,
    role: &str,
) -> Result<(bool, bool), Error> {
    let roles = all_roles(engine, txn)?;
    let superuser = is_superuser_role(&roles, role);
    Ok((
        superuser,
        superuser || roles.iter().any(|r| r.name == role && r.create_db),
    ))
}

/// Whether `role` is a superuser role: the bootstrap superuser, which has no role row, or a role
/// with the `SUPERUSER` attribute. Every question of whether a named role is a superuser asks this,
/// so a check by name and a check of the role catalog cannot disagree.
fn is_superuser_role(roles: &[RoleRecord], role: &str) -> bool {
    role == crate::BOOTSTRAP_SUPERUSER || roles.iter().any(|r| r.name == role && r.superuser)
}

/// Whether `user` may administer `role` — grant membership in it, or drop it.
///
/// True for a superuser, for a role with the `CREATEROLE` attribute, and for a member holding the
/// admin option on that membership. Only a superuser may administer a role from which a member
/// can reach a superuser role, that is the bootstrap superuser or a role with the `SUPERUSER`
/// attribute: the role itself, or any role it may `SET ROLE` into.
///
/// # Errors
/// Propagates storage errors.
pub fn may_administer_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    role: &str,
) -> Result<bool, Error> {
    let (effective, superuser) = resolve_session(engine, txn, user)?;
    if superuser {
        return Ok(true);
    }
    let roles = all_roles(engine, txn)?;
    let memberships = all_memberships(engine, txn)?;
    // Granting membership in a SUPERUSER role hands out superuser, exactly what minting one is
    // (`analyze_create_role` already blocks that for a non-superuser). Membership is the second
    // door to the same place, so a non-superuser may never administer a superuser role, even
    // holding CREATEROLE or ADMIN on it. A member of `role` may also switch into every role `role`
    // belongs to, so a role that belongs to a superuser role is one too for this purpose.
    if membership_closure_from(&memberships, role)
        .iter()
        .any(|reached| is_superuser_role(&roles, reached))
    {
        return Ok(false);
    }
    if roles
        .iter()
        .any(|r| r.create_role && effective.contains(&r.name))
    {
        return Ok(true);
    }
    Ok(memberships
        .iter()
        .any(|e| e.role == role && e.admin && effective.contains(&e.member)))
}

/// Whether `user` may rename `role`.
///
/// True for a superuser. Another session needs both `CREATEROLE` and the admin option on `role`,
/// and never renames a role from which a member can reach a superuser role (see
/// [`may_administer_role`]). Either one alone is not enough: renaming a role changes which login
/// acts as it.
///
/// # Errors
/// Propagates storage errors.
pub fn may_rename_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    role: &str,
) -> Result<bool, Error> {
    let (effective, superuser) = resolve_session(engine, txn, user)?;
    if superuser {
        return Ok(true);
    }
    let roles = all_roles(engine, txn)?;
    let memberships = all_memberships(engine, txn)?;
    if membership_closure_from(&memberships, role)
        .iter()
        .any(|reached| is_superuser_role(&roles, reached))
    {
        return Ok(false);
    }
    let create_role = roles
        .iter()
        .any(|r| r.create_role && effective.contains(&r.name));
    Ok(create_role
        && memberships
            .iter()
            .any(|e| e.role == role && e.admin && effective.contains(&e.member)))
}

/// The error a denied check raises.
///
/// Centralised so every denial reads the same way and none of them leaks whether the object
/// exists — a message that distinguished "no such table" from "not allowed" would be a probe for
/// the schema.
#[must_use]
pub fn denied(kind: ObjectKind, object: &str, privilege: Privilege) -> Error {
    Error::PermissionDenied(format!(
        "{privilege} on {noun} `{object}`",
        privilege = privilege.as_str(),
        noun = kind.noun(),
    ))
}

#[cfg(test)]
mod may_name_tests {
    use super::may_name;

    /// A row may name a text exactly when its bytes hold the text's bytes somewhere.
    #[test]
    fn a_row_may_name_a_text_only_when_it_holds_its_bytes() {
        assert!(may_name(b"\x03table\x02v1\x05alice", "v1"));
        assert!(may_name(b"vvv1", "v1"));
        assert!(may_name(b"abc", "abc"));
        assert!(may_name(b"abc", ""));
        assert!(!may_name(b"abc", "abcd"));
        assert!(!may_name(b"v2v3", "v1"));
        assert!(!may_name(b"", "a"));
        assert!(!may_name(b"aaab", "aac"));
    }
}
