//! `ALTER TABLE | VIEW | SEQUENCE | INDEX name RENAME TO new_name` of a relation no table holds the
//! name of: a view, which is renamed, or a sequence or an index, which keep the name they were made
//! with.
//!
//! A plain view is a set of catalog rows filed under its catalog key (the bare name in the default
//! schema, `schema.name` in any other): its definition, its column names, its check option, what
//! the names of its body were bound to, the schema of a dotted key, its owner and grants, its
//! comment, its `INSTEAD OF` triggers and the functions its body and triggers call. A rename moves
//! each of them to the new key in the view's transaction, so it rolls back with it. A definition
//! kept as SQL text that names the view (another view, a materialized view, a function, a policy,
//! a trigger) would stop resolving, and refuses the rename, as it refuses the rename of a table.
#![allow(clippy::wildcard_imports)]

use super::*;
use crate::ast::RenamedAs;

/// Run the rename `RenameRelation` plans: find the relation `name` of `schema` (for a bare name,
/// also an index of another schema's table), check the session owns it and that the statement may
/// rename it, then rename the view or refuse the sequence or the index.
///
/// # Errors
/// `42P01` when nothing holds the name (a notice instead with `if_exists`); `42501` when the
/// session does not own it; `42809` when `ALTER VIEW` or `ALTER SEQUENCE` names another kind;
/// `0A000` for a sequence or an index; for a view, `42P07` when the new name is taken, `2BP01`
/// when a definition names the view; `40001` on a conflict with another transaction; storage
/// errors.
pub(super) fn run_rename_relation(
    plan: &crate::planner::RenameRelationPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let (schema, qualified, name, written) = (
        plan.schema.as_str(),
        plan.qualified,
        plan.name.as_str(),
        plan.written,
    );
    let done = ExecutionResult::RelationRenamed(written);
    temp_schemas::check_pinned(engine, txn, schema)?;
    let display = if qualified {
        crate::analyzer::qualified_display(schema, name)
    } else {
        name.to_owned()
    };
    let Some((schema, held)) = find(schema, qualified, name, written, engine, txn)? else {
        if plan.if_exists {
            crate::notice::skipped_missing(&format!("relation \"{display}\""));
            return Ok(done);
        }
        return Err(match written {
            RenamedAs::Sequence | RenamedAs::Index => Error::Coded {
                message: format!("relation \"{display}\" does not exist"),
                sqlstate: "42P01",
            },
            _ => Error::TableNotFound { name: display },
        });
    };
    let schema = schema.as_str();
    require_owner(held, schema, name, &display, engine, txn)?;
    let wanted = match written {
        RenamedAs::View => Some(Relation::View),
        RenamedAs::Sequence => Some(Relation::Sequence),
        _ => None,
    };
    if let Some(wanted) = wanted
        && held != wanted
    {
        return Err(Error::WrongObjectType(format!(
            "\"{display}\" is not {}",
            wanted.with_article()
        )));
    }
    match held {
        Relation::View => {
            rename_view(schema, name, &plan.new_name, engine, txn)?;
            Ok(done)
        },
        Relation::Sequence | Relation::Index => {
            let what = if held == Relation::Sequence {
                "sequence"
            } else {
                "index"
            };
            Err(Error::Coded {
                message: format!(
                    "cannot rename {what} \"{display}\": {} keeps the name it was created with",
                    held.with_article()
                ),
                sqlstate: "0A000",
            })
        },
        // The statement was analyzed without a table of the name: one that is there now was made
        // since, and a materialized view without its table is one an earlier release left.
        Relation::Table => Err(Error::Coded {
            message: format!(
                "relation \"{display}\" was created while the rename ran; run it again"
            ),
            sqlstate: "40001",
        }),
        Relation::MaterializedView => Err(Error::Coded {
            message: format!(
                "cannot rename materialized view \"{display}\": its rows have no table; drop it \
                 and create it again"
            ),
            sqlstate: "0A000",
        }),
    }
}

/// The session must own the relation `held` that `name` holds in `schema`, or be a superuser: an
/// index is its table's owner's.
///
/// # Errors
/// `42501` when it does not; storage errors.
fn require_owner(
    held: Relation,
    schema: &str,
    name: &str,
    display: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let key = crate::analyzer::qualified_display(schema, name);
    match held {
        Relation::View | Relation::MaterializedView => {
            ownership::require_view(engine, txn, &key, held, "rename")?;
        },
        Relation::Sequence => {
            ownership::require(engine, txn, ast::ObjectKind::Sequence, &key, "rename")?;
        },
        Relation::Index => {
            let owners = comment::index_owners(engine, txn, Some(schema), name)?;
            // An index with no user table behind it is a system catalog's.
            if owners.is_empty() {
                return Err(Error::PermissionDenied(format!(
                    "index \"{display}\" belongs to a system catalog and cannot be renamed"
                )));
            }
            for (owner_schema, table) in &owners {
                ownership::require_relation(
                    engine,
                    txn,
                    owner_schema,
                    table,
                    "rename an index on",
                )?;
            }
        },
        Relation::Table => {
            ownership::require_relation(engine, txn, schema, name, "rename")?;
        },
    }
    Ok(())
}

/// The relation the rename names, with its schema: the one `name` holds in `schema`, else, for a
/// bare name written as `ALTER TABLE` or `ALTER INDEX`, an index of that name the search path
/// reaches, in the schema of its table.
fn find(
    schema: &str,
    qualified: bool,
    name: &str,
    written: RenamedAs,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<(String, Relation)>, Error> {
    if let Some(held) = relation_named(engine, txn, schema, name)? {
        return Ok(Some((schema.to_owned(), held)));
    }
    if qualified || !matches!(written, RenamedAs::Table | RenamedAs::Index) {
        return Ok(None);
    }
    Ok(comment::resolve_index(engine, txn, None, name)?
        .map(|(owner_schema, _)| (owner_schema, Relation::Index)))
}

/// Rename the plain view `name` of `schema` to `new_name`: every catalog row filed under its key
/// moves to the new key.
fn rename_view(
    schema: &str,
    name: &str,
    new_name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let old_key = crate::analyzer::qualified_display(schema, name);
    let new_key = crate::analyzer::qualified_display(schema, new_name);
    // A drop or a replacement of the view, and a materialized view being created over it, hold
    // the view too: whichever comes second is refused.
    lock_view(
        engine,
        txn,
        &old_key,
        nusadb_core::engine::RowLockMode::Exclusive,
    )?;
    ambiguous_keys::refuse_dotted_name("view", Some(schema), new_name)?;
    require_renamed_name_free(engine, txn, schema, new_name)?;
    ownership::require_key_free(
        engine,
        txn,
        ast::ObjectKind::Table,
        &ownership::view_object(&new_key),
    )?;
    // The owner row and the grants, under the key the owner catalog files the view by.
    let from = ownership::relation_owner_key(engine, txn, &old_key, Relation::View)?.ok_or_else(
        || Error::Coded {
            message: format!(
                "view \"{old_key}\" cannot be renamed: a table of another schema is filed under \
                 the same name; drop the view and create it again under a name of its own"
            ),
            sqlstate: "0A000",
        },
    )?;
    ddl::refuse_relation_rename_with_dependents(schema, name, Some(&old_key), engine, txn)?;

    // The definition, at a new place: what its names were bound to is recorded for that place.
    let made_at = view_def_tid(engine, txn, VIEW_CATALOG, &old_key)?;
    let Some(definition) = load_view_def(engine, txn, VIEW_CATALOG, &old_key)? else {
        return Err(Error::TableNotFound { name: old_key });
    };
    let moved_at = store_view_def_at(engine, txn, VIEW_CATALOG, &new_key, &definition)?;
    delete_view_def(engine, txn, VIEW_CATALOG, &old_key)?;
    // Its column names, its check option and whether it runs as its owner.
    for catalog in [
        VIEW_COLUMNS_CATALOG,
        VIEW_CHECK_CATALOG,
        VIEW_SECURITY_CATALOG,
    ] {
        move_view_row(engine, txn, catalog, &old_key, &new_key, |row| row)?;
    }
    // The sequences it names by identity follow the definition row to its new place, as a note
    // written for it ([`seq_identity`]).
    seq_identity::rename(
        engine,
        txn,
        VIEW_PATH_CATALOG,
        (&old_key, made_at),
        (&new_key, Some(moved_at)),
    )?;
    // A binding record made for the definition row follows it to its new place. A record of
    // another place, or of an earlier form, moves as it is: the view still resolves its names as
    // it did, through its reader's path.
    let made_at = made_at.map(tid_text);
    move_view_row(
        engine,
        txn,
        VIEW_PATH_CATALOG,
        &old_key,
        &new_key,
        |record| match record
            .strip_prefix(BINDING_RECORD)
            .and_then(|rest| rest.split_once('\u{0}'))
        {
            Some((at, bindings)) if made_at.as_deref() == Some(at) => {
                format!("{BINDING_RECORD}{}\u{0}{bindings}", tid_text(moved_at))
            },
            _ => record,
        },
    )?;
    // The schema of a dotted key.
    object_schema::forget(engine, txn, object_schema::VIEW, &old_key)?;
    object_schema::record(engine, txn, object_schema::VIEW, &new_key, schema)?;
    // Owner and grants, table-wide and on columns.
    crate::rbac::rename_owned_object(
        engine,
        txn,
        ast::ObjectKind::Table,
        &from,
        &ownership::view_object(&new_key),
    )?;
    comment::rename_view(engine, txn, &old_key, &new_key)?;
    // Its `INSTEAD OF` triggers, filed under the view's schema and name, and what they and the
    // view's body call.
    trigger::rename_triggers_for_table(engine, txn, schema, name, new_name)?;
    routine_deps::rename_view(engine, txn, &old_key, &new_key)?;
    routine_deps::rename_table(engine, txn, schema, name, new_name)?;
    // The place of the definition row last read is no longer the view's.
    forget_last_view_row();
    Ok(())
}

/// Move the row of `catalog` filed under `old` to `new`, changed by `change`, replacing any row
/// left under `new`.
fn move_view_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    old: &str,
    new: &str,
    change: impl FnOnce(String) -> String,
) -> Result<(), Error> {
    match load_view_def(engine, txn, catalog, old)? {
        Some(row) => {
            store_view_def(engine, txn, catalog, new, &change(row))?;
            delete_view_def(engine, txn, catalog, old)?;
        },
        None => {
            delete_view_def(engine, txn, catalog, new)?;
        },
    }
    Ok(())
}
