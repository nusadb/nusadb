//! `information_schema.triggers`, `information_schema.nusadb_policies` and
//! `information_schema.nusadb_matviews`: the triggers, row-level security policies and materialized
//! views a role may see, under the rules of `info_access`.
//!
//! A trigger is listed to a role that sees its table's constraints (it owns the table, or holds a
//! privilege other than `SELECT` on it or on one of its columns); its `WHEN` condition, and an
//! action written in place rather than as `EXECUTE FUNCTION`, to the table's owner only. A policy
//! and a materialized view are listed to a role that sees the table in `information_schema.tables`;
//! a materialized view's query to its owner only.

use std::collections::HashMap;

use super::*;
use crate::ast::ObjectKind;

/// `information_schema.triggers`: one row per trigger and event it fires on, for the triggers the
/// session may see.
pub(super) fn triggers(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let book = super::info_access::book(engine, txn)?;
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    let mut keys = super::info_access::ObjectKeys::new(&book);
    let mut definitions = book.definitions(engine, txn);
    let mut listed = super::trigger::listed_triggers(engine, txn)?;
    listed.retain(|t| keys.sees_table_rules(&book, &t.schema, &t.table));
    // The place of each trigger among those of its table firing on the same event, timing and
    // orientation, in the order of their names.
    let mut order: HashMap<
        (String, String, &'static str, &'static str, &'static str),
        Vec<String>,
    > = HashMap::new();
    for t in &listed {
        for event in &t.events {
            order
                .entry((
                    t.schema.clone(),
                    t.table.clone(),
                    event.as_str(),
                    t.timing.as_str(),
                    t.for_each.as_str(),
                ))
                .or_default()
                .push(t.name.clone());
        }
    }
    for names in order.values_mut() {
        names.sort();
    }
    let text = |s: &str| ast::Value::Text(s.to_owned());
    let mut rows = Vec::new();
    for t in &listed {
        let owner = keys.owns_definition(&mut definitions, &t.schema, &t.table)?;
        let condition = match &t.when {
            Some(when) if owner => text(when),
            _ => ast::Value::Null,
        };
        // An action that calls a function names it; one written in place is the trigger's body.
        let statement = if owner || super::trigger::execute_function_target(&t.action).is_some() {
            text(&t.action)
        } else {
            ast::Value::Null
        };
        let timing = match t.timing {
            ast::TriggerTiming::Before => "BEFORE",
            ast::TriggerTiming::After => "AFTER",
            ast::TriggerTiming::InsteadOf => "INSTEAD OF",
        };
        let orientation = match t.for_each {
            ast::TriggerForEach::Row => "ROW",
            ast::TriggerForEach::Statement => "STATEMENT",
        };
        for event in &t.events {
            let place = order
                .get(&(
                    t.schema.clone(),
                    t.table.clone(),
                    event.as_str(),
                    t.timing.as_str(),
                    t.for_each.as_str(),
                ))
                .and_then(|names| names.iter().position(|n| *n == t.name))
                .map_or(0, |at| at + 1);
            rows.push(vec![
                catalog.clone(),
                text(&t.schema),
                text(&t.name),
                text(&event.as_str().to_uppercase()),
                catalog.clone(),
                text(&t.schema),
                text(&t.table),
                ast::Value::Int(i64::try_from(place).unwrap_or(0)),
                condition.clone(),
                statement.clone(),
                text(orientation),
                text(timing),
                ast::Value::Null,
                ast::Value::Null,
                ast::Value::Null,
                ast::Value::Null,
                ast::Value::Null,
            ]);
        }
    }
    Ok(rows)
}

/// `information_schema.nusadb_policies`: one row per row-level security policy on a table the
/// session may see.
pub(super) fn policies(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let book = super::info_access::book(engine, txn)?;
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    let mut keys = super::info_access::ObjectKeys::new(&book);
    let mut rows = Vec::new();
    for (schema, table, policy) in super::all_policies(engine, txn)? {
        if !keys.sees_table(&book, &schema, &table) {
            continue;
        }
        let roles = if policy.roles.is_empty() {
            vec![ast::Value::Text(crate::ast::PUBLIC_GRANTEE.to_owned())]
        } else {
            policy.roles.into_iter().map(ast::Value::Text).collect()
        };
        rows.push(vec![
            catalog.clone(),
            ast::Value::Text(schema),
            ast::Value::Text(table),
            ast::Value::Text(policy.name),
            ast::Value::Text(
                if policy.permissive {
                    "PERMISSIVE"
                } else {
                    "RESTRICTIVE"
                }
                .to_owned(),
            ),
            ast::Value::Array(roles),
            ast::Value::Text(policy.command.as_str().to_owned()),
            policy.using.map_or(ast::Value::Null, ast::Value::Text),
            policy.check.map_or(ast::Value::Null, ast::Value::Text),
        ]);
    }
    Ok(rows)
}

/// `information_schema.nusadb_matviews`: one row per materialized view the session may see, with
/// its query for a session that owns it (`NULL` for any other).
pub(super) fn matviews(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let book = super::info_access::book(engine, txn)?;
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    let mut keys = super::info_access::ObjectKeys::new(&book);
    let mut definitions = book.definitions(engine, txn);
    let mut rows = Vec::new();
    let attributed = super::object_schema::load(engine, txn)?;
    for row in super::ddl::scan_text_catalog(engine, txn, super::MATVIEW_CATALOG, &[3, 2])? {
        let mut cells = row.into_iter();
        let (Some(key), Some(definition)) = (cells.next(), cells.next()) else {
            continue;
        };
        let (schema, name) = match cells.next() {
            Some(schema) => (schema, key),
            None => super::object_schema::default_schema_split(
                &attributed,
                super::object_schema::MATVIEW,
                &key,
            ),
        };
        let object = keys.table(&schema, &name);
        if object.is_some_and(|object| !super::info_access::sees_table(&book, object)) {
            continue;
        }
        let owned = match object {
            Some(object) => definitions.owns(ObjectKind::Table, object)?,
            None => true,
        };
        let definition = if owned {
            ast::Value::Text(definition)
        } else {
            ast::Value::Null
        };
        rows.push(vec![
            catalog.clone(),
            ast::Value::Text(schema),
            ast::Value::Text(name),
            definition,
        ]);
    }
    Ok(rows)
}
