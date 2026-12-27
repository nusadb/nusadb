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

/// Read the body `body` of the SQL function `name`, whose parameters are `param_names`. A name
/// qualified with the function's name that names one of them (`name.x`) is read as that
/// parameter's position ([`crate::params::qualified_parameters`]).
///
/// # Errors
/// `0A000` when the body is not a `SELECT` of a single expression, or holds what a SQL function
/// body cannot (see [`crate::parser::sql_function_body_refusal`]; both are refused when the
/// function is made, and a body stored before is refused here); a syntax error when the text does
/// not parse.
pub(crate) fn sql_function_body(
    name: &str,
    body: &str,
    param_names: &[String],
) -> Result<SqlFunctionBody, Error> {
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
    if let Some(refusal) = crate::parser::sql_function_body_refusal(&select) {
        return Err(Error::Unsupported(format!("function `{name}`: {refusal}")));
    }
    if !name.is_empty() && body.to_ascii_lowercase().contains(&format!("{name}.")) {
        crate::params::qualified_parameters(&mut select, name, param_names)?;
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
/// parameters (by position and by the names `param_names`) as
/// [`crate::params::substitute_param_select`] puts them, as a scalar subquery.
///
/// # Errors
/// As [`crate::params::substitute_param_exprs`].
pub(crate) fn query_call(
    mut select: ast::Select,
    args: &[ast::Expr],
    param_names: &[String],
) -> Result<ast::Expr, Error> {
    crate::params::substitute_param_select(&mut select, args, param_names)?;
    Ok(ast::Expr::ScalarSubquery(Box::new(select)))
}

/// The first column `expr`, the expression of a body inlined in place of a call, names outside
/// its subqueries that is not one of `param_names`. Out there the body has no table of its own, so
/// such a name could only be read from the query that calls the function, which a body never does.
pub(crate) fn name_outside_subqueries(expr: &ast::Expr, param_names: &[String]) -> Option<String> {
    let found = std::cell::RefCell::new(None);
    any_part(expr, &|part| {
        let name = match part {
            ast::Expr::Column(name) if !param_names.contains(name) => name.clone(),
            ast::Expr::QualifiedColumn { table, column } => format!("{table}.{column}"),
            _ => return false,
        };
        *found.borrow_mut() = Some(name);
        true
    });
    found.into_inner()
}

/// Whether `expr`, the expression of a body inlined in place of a call, holds a subquery.
pub(crate) fn holds_a_subquery(expr: &ast::Expr) -> bool {
    any_part(expr, &|part| {
        matches!(
            part,
            ast::Expr::ScalarSubquery(_)
                | ast::Expr::Exists { .. }
                | ast::Expr::InSubquery { .. }
                | ast::Expr::QuantifiedComparison { .. }
        )
    })
}

/// Whether `expr`, outside its subqueries, holds an aggregate, a window function or a
/// set-returning function: each makes the `SELECT` it is the expression of compute over rows
/// rather than one value.
fn makes_a_query(expr: &ast::Expr) -> bool {
    any_part(expr, &|part| {
        matches!(
            part,
            ast::Expr::Aggregate { .. }
                | ast::Expr::WindowFunction(_)
                | ast::Expr::WithinGroup(_)
                | ast::Expr::SetReturning { .. }
        )
    })
}

/// Whether `expr` or a part of it outside its subqueries is one `is` holds for. The parts of an
/// aggregate, a window function or a set-returning function are not looked into.
fn any_part(expr: &ast::Expr, is: &dyn Fn(&ast::Expr) -> bool) -> bool {
    crate::stack::grow_if_short(|| is(expr) || any_part_step(expr, is))
}

/// The parts [`any_part`] looks into, with the stack to go on with.
fn any_part_step(expr: &ast::Expr, is: &dyn Fn(&ast::Expr) -> bool) -> bool {
    let one = |expr: &ast::Expr| any_part(expr, is);
    let any = |exprs: &[ast::Expr]| exprs.iter().any(one);
    let opt = |expr: Option<&ast::Expr>| expr.is_some_and(one);
    match expr {
        ast::Expr::Aggregate { .. }
        | ast::Expr::WindowFunction(_)
        | ast::Expr::WithinGroup(_)
        | ast::Expr::SetReturning { .. }
        | ast::Expr::Literal(_)
        | ast::Expr::Column(_)
        | ast::Expr::QualifiedColumn { .. }
        | ast::Expr::Parameter(_)
        | ast::Expr::Spliced(_)
        | ast::Expr::ScalarSubquery(_)
        | ast::Expr::Exists { .. } => false,
        ast::Expr::Binary { left, right, .. } | ast::Expr::IsDistinctFrom { left, right, .. } => {
            one(left) || one(right)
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
        | ast::Expr::QuantifiedComparison { expr, .. } => one(expr),
        ast::Expr::InList { expr, list, .. } => one(expr) || any(list),
        ast::Expr::Between {
            expr, low, high, ..
        } => one(expr) || one(low) || one(high),
        ast::Expr::Overlaps { s1, e1, s2, e2 } => [s1, e1, s2, e2].into_iter().any(|e| one(e)),
        ast::Expr::Like { expr, pattern, .. }
        | ast::Expr::SimilarTo { expr, pattern, .. }
        | ast::Expr::RegexMatch { expr, pattern, .. } => one(expr) || one(pattern),
        ast::Expr::Case {
            operand,
            branches,
            default,
        } => {
            opt(operand.as_deref())
                || branches.iter().any(|b| one(&b.when) || one(&b.then))
                || opt(default.as_deref())
        },
        ast::Expr::Coalesce(args)
        | ast::Expr::ScalarFunction { args, .. }
        | ast::Expr::FunctionCall { args, .. }
        | ast::Expr::Row(args)
        | ast::Expr::ArrayLiteral(args) => any(args),
        ast::Expr::Encrypt { value, key } | ast::Expr::Decrypt { value, key } => {
            one(value) || one(key)
        },
        ast::Expr::QuantifiedArray { expr, array, .. } => one(expr) || one(array),
        ast::Expr::Subscript { base, index } => one(base) || one(index),
        ast::Expr::ArraySlice { base, lower, upper } => {
            one(base) || opt(lower.as_deref()) || opt(upper.as_deref())
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_query(body: &str) -> bool {
        matches!(
            sql_function_body("f", body, &[]).unwrap(),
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
                matches!(
                    sql_function_body("f", body, &[]),
                    Err(Error::Unsupported(_))
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn a_query_call_puts_the_arguments_in_every_clause_and_positions_in_subqueries() {
        let SqlFunctionBody::Query(select) = sql_function_body(
            "f",
            "SELECT x + $1 WHERE EXISTS (SELECT 1 FROM t WHERE a IN (SELECT b FROM u WHERE b = $1 \
             AND c = x)) GROUP BY x HAVING $1 > 0 ORDER BY x LIMIT 1",
            &["x".to_owned()],
        )
        .unwrap() else {
            panic!("a query");
        };
        let five = ast::Expr::Literal(ast::Value::Int(5));
        let call = query_call(*select, std::slice::from_ref(&five), &["x".to_owned()]).unwrap();
        let ast::Expr::ScalarSubquery(select) = call else {
            panic!("a scalar subquery");
        };
        let key = ast::Expr::Coalesce(vec![five.clone()]);
        assert!(matches!(
            &select.projection[0],
            ast::SelectItem::Expr { expr: ast::Expr::Binary { left, right, .. }, .. }
                if **left == five && **right == five
        ));
        let Some(ast::Expr::Exists { subquery, .. }) = &select.filter else {
            panic!("the EXISTS");
        };
        let Some(ast::Expr::InSubquery { subquery, .. }) = &subquery.filter else {
            panic!("the IN");
        };
        // By position the parameter is replaced; by name it is left for the analyzer, as a
        // column of the subquery's tables wins over it there.
        let Some(ast::Expr::Binary { left, right, .. }) = &subquery.filter else {
            panic!("the AND");
        };
        assert!(matches!(&**left, ast::Expr::Binary { right, .. } if **right == five));
        assert!(matches!(
            &**right,
            ast::Expr::Binary { right, .. } if **right == ast::Expr::Column("x".to_owned())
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

    #[test]
    fn a_name_outside_the_subqueries_must_be_a_parameter() {
        let names = ["x".to_owned()];
        let body = |text: &str| match sql_function_body("f", text, &[]).unwrap() {
            SqlFunctionBody::Expr(expr) => expr,
            SqlFunctionBody::Query(_) => panic!("an expression"),
        };
        assert_eq!(
            name_outside_subqueries(&body("SELECT x + $1"), &names),
            None
        );
        assert_eq!(
            name_outside_subqueries(&body("SELECT EXISTS (SELECT 1 FROM t WHERE a = y)"), &names),
            None
        );
        assert_eq!(
            name_outside_subqueries(&body("SELECT x + y"), &names),
            Some("y".to_owned())
        );
        assert_eq!(
            name_outside_subqueries(&body("SELECT coalesce(t.x, 0)"), &names),
            Some("t.x".to_owned())
        );
    }
}
