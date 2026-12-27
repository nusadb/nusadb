//! What the body of a SQL function holds, and so how a call of it runs.
//!
//! A body that is `SELECT <expr>` and nothing else is inlined where the function is called: its
//! expression takes the place of the call. Any other body (one with `WHERE`, `GROUP BY`, `HAVING`,
//! `ORDER BY`, `LIMIT`, `OFFSET`, `DISTINCT`, a `WITH` clause, or an aggregate, a window function
//! or a set-returning function in its expression) is a query whose clauses decide whether it
//! yields a row, so each call runs the whole of it as a scalar subquery: no row gives `NULL`, and
//! more than one is an error.
#![allow(
    clippy::redundant_pub_crate,
    reason = "these items are re-exported at crate scope by the parent (`pub(crate) use \
              sql_function_body::...`); the lint's `pub` suggestion would trip `unreachable_pub`"
)]

use crate::ast;
use crate::error::Error;

/// The body of a SQL function, read from its text.
pub(crate) enum SqlFunctionBody {
    /// `SELECT <expr>` and nothing else: the expression is inlined at the call.
    Expr(ast::Expr),
    /// Any other query, run in full for each call.
    Query(Box<ast::Select>),
}

/// Read the body `body` of the SQL function `name`.
///
/// # Errors
/// `0A000` when the body is not a `SELECT` of a single expression, or takes its `LIMIT` or `OFFSET`
/// from a parameter (both refused when the function is made); a syntax error when the text does
/// not parse.
pub(crate) fn sql_function_body(name: &str, body: &str) -> Result<SqlFunctionBody, Error> {
    let ast::Statement::Select(mut select) = crate::parse(body)? else {
        return Err(Error::Unsupported(format!(
            "function `{name}` body is not a SELECT"
        )));
    };
    if select.projection.len() != 1
        || !matches!(
            select.projection.first(),
            Some(ast::SelectItem::Expr { .. })
        )
    {
        return Err(Error::Unsupported(format!(
            "function `{name}` body has no scalar expression"
        )));
    }
    if select.limit_param.is_some() || select.offset_param.is_some() {
        return Err(Error::Unsupported(format!(
            "function `{name}` takes the LIMIT or OFFSET of its body from a parameter, which a SQL \
             function body cannot do"
        )));
    }
    if is_expression_only(&select)
        && let Some(ast::SelectItem::Expr { expr, .. }) = select.projection.pop()
    {
        return Ok(SqlFunctionBody::Expr(expr));
    }
    Ok(SqlFunctionBody::Query(Box::new(select)))
}

/// Whether `select` is `SELECT <expr>` with no other clause, and its expression neither aggregates,
/// nor computes over a window, nor returns a set: inlining the expression then gives what running
/// the query would.
fn is_expression_only(select: &ast::Select) -> bool {
    let ast::Select {
        with,
        distinct,
        projection,
        from,
        filter,
        group_by,
        having,
        order_by,
        limit,
        limit_with_ties,
        offset,
        limit_param,
        offset_param,
        lock,
    } = select;
    let no_grouping = match group_by {
        ast::GroupBy::Expressions(keys) => keys.is_empty(),
        ast::GroupBy::Rollup(_) | ast::GroupBy::Cube(_) | ast::GroupBy::GroupingSets(_) => false,
    };
    with.is_empty()
        && distinct.is_none()
        && from.is_none()
        && filter.is_none()
        && no_grouping
        && having.is_none()
        && order_by.is_empty()
        && limit.is_none()
        && !limit_with_ties
        && offset.is_none()
        && limit_param.is_none()
        && offset_param.is_none()
        && lock.is_none()
        && match projection.as_slice() {
            [ast::SelectItem::Expr { expr, .. }] => !makes_a_query(expr),
            _ => false,
        }
}

/// The expression a call runs for the query body `select`: the query, with `args` in place of the
/// parameters (by position and by the names `param_names`) in its own clauses, as a scalar
/// subquery. A parameter inside a subquery of the body is left as it is, as when an expression body
/// is inlined.
///
/// A parameter in the `ORDER BY`, `GROUP BY` or `DISTINCT ON` of the body whose argument is an
/// integer constant is replaced with that constant cast to `BIGINT`, so that it is not read as the
/// position of an output column. A constant key orders or groups the one row the same whatever its
/// value.
pub(crate) fn query_call(
    mut select: ast::Select,
    args: &[ast::Expr],
    param_names: &[String],
) -> ast::Expr {
    let keys: Vec<ast::Expr> = args
        .iter()
        .map(|arg| match arg {
            ast::Expr::Literal(ast::Value::Int(_)) => ast::Expr::Cast {
                expr: Box::new(arg.clone()),
                target: nusadb_core::ColumnType::BigInt,
                try_cast: false,
            },
            other => other.clone(),
        })
        .collect();
    let put = |expr: &mut ast::Expr| crate::params::substitute_param_exprs(expr, args, param_names);
    let put_key = |expr: &mut ast::Expr| {
        crate::params::substitute_param_exprs(expr, &keys, param_names);
    };
    for item in &mut select.projection {
        if let ast::SelectItem::Expr { expr, .. } = item {
            put(expr);
        }
    }
    if let Some(ast::Distinct::On(on)) = &mut select.distinct {
        on.iter_mut().for_each(put_key);
    }
    if let Some(filter) = &mut select.filter {
        put(filter);
    }
    match &mut select.group_by {
        ast::GroupBy::Expressions(exprs) => exprs.iter_mut().for_each(put_key),
        ast::GroupBy::Rollup(sets)
        | ast::GroupBy::Cube(sets)
        | ast::GroupBy::GroupingSets(sets) => {
            sets.iter_mut().flatten().for_each(put_key);
        },
    }
    if let Some(having) = &mut select.having {
        put(having);
    }
    for item in &mut select.order_by {
        put_key(&mut item.expr);
    }
    ast::Expr::ScalarSubquery(Box::new(select))
}

/// Whether `expr`, outside its subqueries, holds an aggregate, a window function or a
/// set-returning function: each makes the `SELECT` it is the expression of compute over rows
/// rather than one value.
fn makes_a_query(expr: &ast::Expr) -> bool {
    crate::stack::grow_if_short(|| makes_a_query_step(expr))
}

/// [`makes_a_query`], with the stack to go on with.
fn makes_a_query_step(expr: &ast::Expr) -> bool {
    let any = |exprs: &[ast::Expr]| exprs.iter().any(makes_a_query);
    let opt = |expr: Option<&ast::Expr>| expr.is_some_and(makes_a_query);
    match expr {
        ast::Expr::Aggregate { .. }
        | ast::Expr::WindowFunction(_)
        | ast::Expr::WithinGroup(_)
        | ast::Expr::SetReturning { .. } => true,
        ast::Expr::Literal(_)
        | ast::Expr::Column(_)
        | ast::Expr::QualifiedColumn { .. }
        | ast::Expr::Parameter(_)
        | ast::Expr::Spliced(_)
        | ast::Expr::ScalarSubquery(_)
        | ast::Expr::Exists { .. } => false,
        ast::Expr::Binary { left, right, .. } | ast::Expr::IsDistinctFrom { left, right, .. } => {
            makes_a_query(left) || makes_a_query(right)
        },
        ast::Expr::Unary { expr, .. }
        | ast::Expr::IsNull { expr, .. }
        | ast::Expr::IsJson { operand: expr, .. }
        | ast::Expr::IsBool { expr, .. }
        | ast::Expr::Cast { expr, .. }
        | ast::Expr::FieldAccess { base: expr, .. }
        | ast::Expr::AllFields(expr)
        | ast::Expr::CastNamed { expr, .. }
        | ast::Expr::InSubquery { expr, .. }
        | ast::Expr::QuantifiedComparison { expr, .. } => makes_a_query(expr),
        ast::Expr::InList { expr, list, .. } => makes_a_query(expr) || any(list),
        ast::Expr::Between {
            expr, low, high, ..
        } => makes_a_query(expr) || makes_a_query(low) || makes_a_query(high),
        ast::Expr::Overlaps { s1, e1, s2, e2 } => {
            [s1, e1, s2, e2].into_iter().any(|e| makes_a_query(e))
        },
        ast::Expr::Like { expr, pattern, .. }
        | ast::Expr::SimilarTo { expr, pattern, .. }
        | ast::Expr::RegexMatch { expr, pattern, .. } => {
            makes_a_query(expr) || makes_a_query(pattern)
        },
        ast::Expr::Case {
            operand,
            branches,
            default,
        } => {
            opt(operand.as_deref())
                || branches
                    .iter()
                    .any(|b| makes_a_query(&b.when) || makes_a_query(&b.then))
                || opt(default.as_deref())
        },
        ast::Expr::Coalesce(args)
        | ast::Expr::ScalarFunction { args, .. }
        | ast::Expr::FunctionCall { args, .. }
        | ast::Expr::Row(args)
        | ast::Expr::ArrayLiteral(args) => any(args),
        ast::Expr::Encrypt { value, key } | ast::Expr::Decrypt { value, key } => {
            makes_a_query(value) || makes_a_query(key)
        },
        ast::Expr::QuantifiedArray { expr, array, .. } => {
            makes_a_query(expr) || makes_a_query(array)
        },
        ast::Expr::Subscript { base, index } => makes_a_query(base) || makes_a_query(index),
        ast::Expr::ArraySlice { base, lower, upper } => {
            makes_a_query(base) || opt(lower.as_deref()) || opt(upper.as_deref())
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_query(body: &str) -> bool {
        matches!(
            sql_function_body("f", body).unwrap(),
            SqlFunctionBody::Query(_)
        )
    }

    #[test]
    fn an_expression_alone_is_inlined() {
        for body in [
            "SELECT 1",
            "SELECT $1 + x",
            "SELECT (SELECT sum(a) FROM t WHERE a > 0)",
            "SELECT EXISTS (SELECT 1 FROM t GROUP BY a HAVING count(*) > 1)",
            "SELECT coalesce($1, 0) IN (SELECT a FROM t LIMIT 1)",
        ] {
            assert!(!is_query(body), "{body}");
        }
    }

    #[test]
    fn any_other_clause_makes_a_query() {
        for body in [
            "SELECT 1 WHERE false",
            "SELECT 1 LIMIT 0",
            "SELECT 1 OFFSET 1",
            "SELECT 1 FETCH FIRST 0 ROWS ONLY",
            "SELECT 1 GROUP BY 1",
            "SELECT 1 HAVING false",
            "SELECT 1 ORDER BY 1",
            "SELECT DISTINCT 1",
            "WITH c AS (SELECT 1 AS v) SELECT (SELECT v FROM c)",
            "SELECT sum($1)",
            "SELECT 1 + count(*)",
            "SELECT row_number() OVER ()",
            "SELECT generate_series(1, 3)",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY $1)",
        ] {
            assert!(is_query(body), "{body}");
        }
    }

    #[test]
    fn a_limit_from_a_parameter_is_refused() {
        for body in ["SELECT 1 LIMIT $1", "SELECT 1 OFFSET $1"] {
            assert!(
                matches!(sql_function_body("f", body), Err(Error::Unsupported(_))),
                "{body}"
            );
        }
    }

    #[test]
    fn a_query_call_puts_the_arguments_in_every_clause_of_its_own() {
        let SqlFunctionBody::Query(select) = sql_function_body(
            "f",
            "SELECT x + $1 WHERE x > 0 GROUP BY x HAVING $1 > 0 ORDER BY x LIMIT 1",
        )
        .unwrap() else {
            panic!("a query");
        };
        let call = query_call(
            *select,
            &[ast::Expr::Literal(ast::Value::Int(5))],
            &["x".to_owned()],
        );
        let ast::Expr::ScalarSubquery(select) = call else {
            panic!("a scalar subquery");
        };
        let five = ast::Expr::Literal(ast::Value::Int(5));
        let key = ast::Expr::Cast {
            expr: Box::new(five.clone()),
            target: nusadb_core::ColumnType::BigInt,
            try_cast: false,
        };
        assert!(matches!(
            &select.projection[0],
            ast::SelectItem::Expr { expr: ast::Expr::Binary { left, right, .. }, .. }
                if **left == five && **right == five
        ));
        assert!(matches!(
            select.filter,
            Some(ast::Expr::Binary { ref left, .. }) if **left == five
        ));
        assert!(matches!(
            select.having,
            Some(ast::Expr::Binary { ref left, .. }) if **left == five
        ));
        assert_eq!(
            select.group_by,
            ast::GroupBy::Expressions(vec![key.clone()])
        );
        assert_eq!(select.order_by[0].expr, key);
    }
}
