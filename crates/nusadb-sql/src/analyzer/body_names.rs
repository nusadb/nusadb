//! What the unqualified names of a NusaScript body, or of a procedure's list of SQL statements,
//! resolve to when the routine is made: the [`NameBindings`] it keeps, so that a table it read when
//! it was made and that is dropped since fails the call rather than let another schema of its
//! path answer the name.
//!
//! Each statement of the body is analyzed under the routine's path while the bindings are
//! recorded, and each expression a script evaluates (a `DECLARE` default, an assignment, a
//! condition, a `RETURN` value) as a `SELECT` of it. A reference to a name the routine scopes (a
//! parameter, a variable, a loop variable, a `SELECT ... INTO` target, a field of `NEW` or `OLD`,
//! a trigger variable) is read as `NULL` first, as the routine binds it to a value when it runs.
//! Every relation the statement names is then resolved as well, whether or not its analysis
//! reached it ([`super::body_relations`]), so each is bound to what it finds now, or noted as found
//! nowhere ([`BodyReads::unresolved`]): a routine that reads a relation found nowhere is kept
//! frozen until it is replaced ([`super::Frozen::Missing`]), as a relation made later under the
//! name may be anyone's.

use std::collections::HashSet;
use std::sync::Arc;

use super::{BodyReads, Catalog, NameBindings, RoutineNames};
use crate::ast;
use crate::parser::{RaiseText, ScriptBlock, ScriptStmt};

/// The bindings the body `body` (a NusaScript block, or a list of SQL statements) records under
/// `path`, and what else its analysis found it naming ([`BodyReads`]): an object the body makes
/// itself (`CREATE TABLE`, `CREATE TABLE ... AS`, `CREATE VIEW`,
/// `CREATE SEQUENCE`) is not one it reads. A body that does
/// not parse binds nothing.
pub(super) fn script_body_bindings(
    body: &str,
    params: &[String],
    path: &[String],
    catalog: &dyn Catalog,
) -> (NameBindings, BodyReads) {
    let mut statements = Vec::new();
    let mut vars: HashSet<String> = params.iter().cloned().collect();
    vars.extend(ROUTINE_SCOPED.iter().map(|&name| name.to_owned()));
    if crate::parser::is_script(body) {
        let Ok(block) = crate::parser::parse_script(body) else {
            return (NameBindings::default(), BodyReads::default());
        };
        collect_block(&block, &mut statements);
        scoped_block(&block, &mut vars);
    } else if let Ok(list) = crate::parser::parse_statements(body) {
        statements = list;
    }
    if statements.is_empty() {
        return (NameBindings::default(), BodyReads::default());
    }
    let made = made_by(&statements);
    let names = Arc::new(RoutineNames {
        bindings: NameBindings::default(),
        path: path.to_vec(),
        ..Default::default()
    });
    let (((), mut reads), bindings) = super::recording_bindings(|| {
        super::recording_body_reads(|| {
            super::view_path::in_routine_body_of(catalog, &names, super::Temporary::None, |body| {
                for mut statement in statements {
                    let mut scrub = super::body_relations::Scrub::new(&vars, true);
                    scrub.statement(&mut statement);
                    let rows = super::reads_rows(&statement);
                    let _ = super::reading_rows(rows, || crate::analyze(statement, body));
                    for (schema, name) in &scrub.relations {
                        if !is_made(&made, schema.as_deref(), name) {
                            super::body_relations::touch(schema.as_deref(), name, body);
                        }
                    }
                }
            });
        })
    });
    let bindings = settled(bindings, &mut reads, &made);
    (bindings, reads)
}

/// The names a NusaScript body scopes whatever it declares: the rows and variables of a trigger
/// function.
const ROUTINE_SCOPED: &[&str] = &[
    "new",
    "old",
    "tg_op",
    "tg_name",
    "tg_when",
    "tg_level",
    "tg_table_name",
    "tg_table_schema",
    "tg_relname",
    "tg_nargs",
    "tg_argv",
];

/// Whether the relation `name` (of `schema` when one is written) is one `made` holds: a body reads
/// what it makes itself as it makes it, wherever its path puts it.
fn is_made(made: &[(Option<String>, String)], schema: Option<&str>, name: &str) -> bool {
    made.iter().any(|(made_schema, made_name)| {
        made_name == name
            && (made_schema.is_none() || schema.is_none() || made_schema.as_deref() == schema)
    })
}

/// `bindings`, and `reads` with what the body makes left out.
pub(super) fn settled(
    bindings: NameBindings,
    reads: &mut BodyReads,
    made: &[(Option<String>, String)],
) -> NameBindings {
    reads
        .unresolved
        .retain(|(_, name)| !is_made(made, None, name));
    reads
        .qualified
        .retain(|(_, schema, name)| !is_made(made, Some(schema), name));
    bindings
}

/// The names `block` scopes, into `vars`: each variable it declares, each loop variable, each
/// `SELECT ... INTO` target and each name it assigns to.
fn scoped_block(block: &ScriptBlock, vars: &mut HashSet<String>) {
    scoped(&block.body, vars);
    if let Some(handler) = &block.handler {
        scoped(handler, vars);
    }
}

/// [`scoped_block`] for a list of statements.
fn scoped(stmts: &[ScriptStmt], vars: &mut HashSet<String>) {
    fn add(vars: &mut HashSet<String>, name: &str) {
        vars.insert(name.split('.').next().unwrap_or(name).to_owned());
    }
    for stmt in stmts {
        match stmt {
            ScriptStmt::Declare { name, .. } | ScriptStmt::Assign { name, .. } => add(vars, name),
            ScriptStmt::SelectInto { targets, .. } => {
                for target in targets {
                    add(vars, target);
                }
            },
            ScriptStmt::For { var, body, .. } => {
                add(vars, var);
                scoped(body, vars);
            },
            ScriptStmt::If { arms, els } => {
                for (_, body) in arms {
                    scoped(body, vars);
                }
                if let Some(body) = els {
                    scoped(body, vars);
                }
            },
            ScriptStmt::While { body, .. } => scoped(body, vars),
            ScriptStmt::Block(block) => scoped_block(block, vars),
            _ => {},
        }
    }
}

/// The relations and sequences `statements` make, as `(schema written, name)`.
fn made_by(statements: &[ast::Statement]) -> Vec<(Option<String>, String)> {
    statements
        .iter()
        .filter_map(|statement| match statement {
            ast::Statement::CreateTable(t) => Some((t.schema.clone(), t.name.clone())),
            ast::Statement::CreateTableAs(t) => Some((t.schema.clone(), t.name.clone())),
            ast::Statement::CreateView(v) => Some((v.schema.clone(), v.name.clone())),
            ast::Statement::CreateSequence(q) => Some((q.schema.clone(), q.name.clone())),
            _ => None,
        })
        .collect()
}

/// The statements of `block` and of its handler, in order, into `out`.
fn collect_block(block: &ScriptBlock, out: &mut Vec<ast::Statement>) {
    collect(&block.body, out);
    if let Some(handler) = &block.handler {
        collect(handler, out);
    }
}

/// The SQL statements `stmts` run, and a `SELECT` of each expression they evaluate, into `out`.
fn collect(stmts: &[ScriptStmt], out: &mut Vec<ast::Statement>) {
    let expr = |e: &ast::Expr, out: &mut Vec<ast::Statement>| out.push(select_of(e.clone()));
    for stmt in stmts {
        match stmt {
            ScriptStmt::Declare { ty, default, .. } => {
                // The declared type, read as a cast would name it, so a type of the body's
                // declarations is bound as one its expressions name.
                if let Ok(probe) = crate::parser::parse_expression(&format!("CAST(NULL AS {ty})")) {
                    expr(&probe, out);
                }
                if let Some(e) = default {
                    expr(e, out);
                }
            },
            ScriptStmt::Assign { value, .. } => expr(value, out),
            ScriptStmt::If { arms, els } => {
                for (cond, body) in arms {
                    expr(cond, out);
                    collect(body, out);
                }
                if let Some(body) = els {
                    collect(body, out);
                }
            },
            ScriptStmt::While { cond, body } => {
                expr(cond, out);
                collect(body, out);
            },
            ScriptStmt::For {
                low, high, body, ..
            } => {
                expr(low, out);
                expr(high, out);
                collect(body, out);
            },
            ScriptStmt::Perform(e) | ScriptStmt::Raise(e) | ScriptStmt::Return(Some(e)) => {
                expr(e, out);
            },
            ScriptStmt::RaiseMessage { args, .. } => {
                for e in args {
                    expr(e, out);
                }
            },
            ScriptStmt::RaiseWith(spec) => {
                match &spec.message {
                    Some(RaiseText::Format { args, .. }) => {
                        for e in args {
                            expr(e, out);
                        }
                    },
                    Some(RaiseText::Value(e)) => expr(e, out),
                    None => {},
                }
                for (_, e) in &spec.options {
                    expr(e, out);
                }
            },
            ScriptStmt::Sql(statement) => out.push((**statement).clone()),
            ScriptStmt::SelectInto { query, .. } => out.push((**query).clone()),
            ScriptStmt::Block(block) => collect_block(block, out),
            ScriptStmt::Return(None) | ScriptStmt::ReturnRow(_) => {},
        }
    }
}

/// `SELECT expr`.
fn select_of(expr: ast::Expr) -> ast::Statement {
    ast::Statement::Select(ast::Select {
        with: Vec::new(),
        distinct: None,
        projection: vec![ast::SelectItem::Expr { expr, alias: None }],
        from: None,
        filter: None,
        group_by: ast::GroupBy::Expressions(Vec::new()),
        having: None,
        order_by: Vec::new(),
        limit: None,
        limit_with_ties: false,
        limit_param: None,
        offset_param: None,
        offset: None,
        lock: None,
    })
}
