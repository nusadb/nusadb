//! What the unqualified names of a NusaScript body, or of a procedure's list of SQL statements,
//! resolve to when the routine is made: the [`NameBindings`] it keeps, so that a table it read when
//! it was made and that is dropped since fails the call rather than let another schema of its
//! path answer the name.
//!
//! Each statement of the body is analyzed under the routine's path while the bindings are
//! recorded, and each expression a script evaluates (a `DECLARE` default, an assignment, a
//! condition, a `RETURN` value) as a `SELECT` of it. Variables and parameters are not known yet, so
//! an analysis stops at the first name it cannot resolve; what it reached is bound, and the rest is
//! looked up in the path when the routine runs, as before.

use std::sync::Arc;

use super::{Catalog, NameBindings, RoutineNames};
use crate::ast;
use crate::parser::{RaiseText, ScriptBlock, ScriptStmt};

/// The bindings the body `body` (a NusaScript block, or a list of SQL statements) records under
/// `path`. A body that does not parse binds nothing.
pub(super) fn script_body_bindings(
    body: &str,
    path: &[String],
    catalog: &dyn Catalog,
) -> NameBindings {
    let mut statements = Vec::new();
    if crate::parser::is_script(body) {
        let Ok(block) = crate::parser::parse_script(body) else {
            return NameBindings::default();
        };
        collect_block(&block, &mut statements);
    } else if let Ok(list) = crate::parser::parse_statements(body) {
        statements = list;
    }
    if statements.is_empty() {
        return NameBindings::default();
    }
    let names = Arc::new(RoutineNames {
        bindings: NameBindings::default(),
        path: path.to_vec(),
        ..Default::default()
    });
    let ((), bindings) = super::recording_bindings(|| {
        super::view_path::in_routine_body_of(catalog, &names, false, |body| {
            for statement in statements {
                let _ = crate::analyze(statement, body);
            }
        });
    });
    bindings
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
            ScriptStmt::Declare { default, .. } => {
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
