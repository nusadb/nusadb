//! How many times a query names one of its CTEs: what decides whether the CTE is inlined into the
//! one place that reads it, computed once and its rows shared between several, or not run at all.
//!
//! The count walks the statement's text, so it holds before anything is analyzed. It counts every
//! unqualified relation of the CTE's name wherever it sits, in the CTEs after it and in the query
//! (a join, a derived table, a subquery in any expression, a set operation), including one an inner
//! `WITH` of the same name would shadow. It can only count too many, which computes a CTE once
//! where it could have been inlined: the same rows, read the same way.

use crate::ast;

/// How many times each CTE of `with` is read, by its place: in the CTEs after it and in `body`.
/// One walk over the clause counts them all.
pub(super) fn reads_of_each(with: &[ast::Cte], body: Body<'_>) -> Vec<usize> {
    let mut reads = Reads {
        places: with
            .iter()
            .enumerate()
            .map(|(at, cte)| (cte.name.as_str(), at))
            .collect(),
        counts: vec![0; with.len()],
        before: 0,
    };
    for (at, cte) in with.iter().enumerate() {
        // A CTE's body reads only the ones declared before it.
        reads.before = at;
        reads.cte(cte);
    }
    reads.before = with.len();
    match body {
        Body::Select(select) => reads.select_without_with(select),
        Body::SetOperation(set) => {
            reads.set_body(&set.body);
            reads.order_by(&set.order_by);
        },
    }
    reads.counts
}

/// The query a `WITH` clause is attached to.
#[derive(Clone, Copy)]
pub(super) enum Body<'a> {
    /// A `SELECT`, whose own `WITH` is the clause being counted for.
    Select(&'a ast::Select),
    /// A set operation, whose own `WITH` is the clause being counted for.
    SetOperation(&'a ast::SetOperation),
}

/// The walk: the place of each CTE by name, how many times each was met, and how many of them the
/// text being walked can read (the ones declared before it).
struct Reads<'a> {
    places: std::collections::HashMap<&'a str, usize>,
    counts: Vec<usize>,
    before: usize,
}

impl Reads<'_> {
    fn cte(&mut self, cte: &ast::Cte) {
        match &cte.body {
            ast::CteBody::Query(q) => self.set_body(q),
            ast::CteBody::Modifying(stmt) => self.statement(stmt),
        }
    }

    fn statement(&mut self, stmt: &ast::Statement) {
        match stmt {
            ast::Statement::Select(select) => self.select(select),
            ast::Statement::SetOperation(set) => self.set_operation(set),
            ast::Statement::Insert(insert) => {
                match &insert.source {
                    ast::InsertSource::Values(rows) => {
                        for expr in rows.iter().flatten().flatten() {
                            self.expr(expr);
                        }
                    },
                    ast::InsertSource::Select(select) => self.select(select),
                    ast::InsertSource::DefaultValues => {},
                }
                self.items(&insert.returning);
            },
            ast::Statement::Update(update) => {
                for value in update.assignments.iter().filter_map(|a| a.value.as_ref()) {
                    self.expr(value);
                }
                self.from(update.from.as_ref());
                self.opt(update.filter.as_ref());
                self.items(&update.returning);
            },
            ast::Statement::Delete(delete) => {
                self.from(delete.using.as_ref());
                self.opt(delete.filter.as_ref());
                self.items(&delete.returning);
            },
            _ => {},
        }
    }

    fn set_operation(&mut self, set: &ast::SetOperation) {
        for cte in &set.with {
            self.cte(cte);
        }
        self.set_operation_without_with(set);
    }

    fn set_operation_without_with(&mut self, set: &ast::SetOperation) {
        self.set_body(&set.body);
        self.order_by(&set.order_by);
    }

    fn set_body(&mut self, body: &ast::SelectBody) {
        crate::stack::grow_if_short(move || self.set_body_step(body));
    }

    /// [`set_body`], with the stack to go on with.
    fn set_body_step(&mut self, body: &ast::SelectBody) {
        match body {
            ast::SelectBody::Select(select) => self.select(select),
            ast::SelectBody::SetOp { left, right, .. } => {
                self.set_body(left);
                self.set_body(right);
            },
        }
    }

    fn select(&mut self, select: &ast::Select) {
        for cte in &select.with {
            self.cte(cte);
        }
        self.select_without_with(select);
    }

    fn select_without_with(&mut self, select: &ast::Select) {
        if let Some(ast::Distinct::On(exprs)) = &select.distinct {
            for expr in exprs {
                self.expr(expr);
            }
        }
        self.items(&select.projection);
        self.from(select.from.as_ref());
        self.opt(select.filter.as_ref());
        match &select.group_by {
            ast::GroupBy::Expressions(keys) => {
                for key in keys {
                    self.expr(key);
                }
            },
            ast::GroupBy::Rollup(sets)
            | ast::GroupBy::Cube(sets)
            | ast::GroupBy::GroupingSets(sets) => {
                for expr in sets.iter().flatten() {
                    self.expr(expr);
                }
            },
        }
        self.opt(select.having.as_ref());
        self.order_by(&select.order_by);
    }

    fn order_by(&mut self, order_by: &[ast::OrderByItem]) {
        for item in order_by {
            self.expr(&item.expr);
        }
    }

    fn items(&mut self, items: &[ast::SelectItem]) {
        for item in items {
            if let ast::SelectItem::Expr { expr, .. } = item {
                self.expr(expr);
            }
        }
    }

    fn from(&mut self, from: Option<&ast::FromClause>) {
        let Some(from) = from else { return };
        self.table(&from.base);
        for join in &from.joins {
            self.table(&join.table);
            if let ast::JoinCondition::On(expr) = &join.condition {
                self.expr(expr);
            }
        }
    }

    fn table(&mut self, table: &ast::TableRef) {
        if let Some(subquery) = &table.subquery {
            self.select(subquery);
        } else if let Some(values) = &table.values {
            for expr in values.iter().flatten() {
                self.expr(expr);
            }
        } else if let Some(set) = &table.set_op {
            self.set_operation(set);
        } else if table.schema.is_none()
            && let Some(&at) = self.places.get(table.name.as_str())
            && at < self.before
            && let Some(count) = self.counts.get_mut(at)
        {
            *count += 1;
        }
    }

    fn opt(&mut self, expr: Option<&ast::Expr>) {
        if let Some(expr) = expr {
            self.expr(expr);
        }
    }

    fn window_bound(&mut self, bound: &ast::WindowFrameBound) {
        match bound {
            ast::WindowFrameBound::Preceding(e) | ast::WindowFrameBound::Following(e) => {
                self.expr(e);
            },
            ast::WindowFrameBound::UnboundedPreceding
            | ast::WindowFrameBound::CurrentRow
            | ast::WindowFrameBound::UnboundedFollowing => {},
        }
    }

    /// An expression, walked with every kind it may be, so the compiler names any new kind that
    /// may hold a subquery.
    fn expr(&mut self, expr: &ast::Expr) {
        crate::stack::grow_if_short(|| self.expr_step(expr));
    }

    /// [`Self::expr`], with the stack to go on with.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per expression variant; length tracks the AST"
    )]
    fn expr_step(&mut self, expr: &ast::Expr) {
        match expr {
            ast::Expr::Parameter(_)
            | ast::Expr::Spliced(_)
            | ast::Expr::Literal(_)
            | ast::Expr::Column(_)
            | ast::Expr::QualifiedColumn { .. } => {},
            ast::Expr::Binary { left, right, .. }
            | ast::Expr::IsDistinctFrom { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            },
            ast::Expr::Unary { expr, .. }
            | ast::Expr::IsNull { expr, .. }
            | ast::Expr::IsJson { operand: expr, .. }
            | ast::Expr::IsBool { expr, .. }
            | ast::Expr::Cast { expr, .. }
            | ast::Expr::FieldAccess { base: expr, .. }
            | ast::Expr::AllFields(expr)
            | ast::Expr::CastNamed { expr, .. } => self.expr(expr),
            ast::Expr::InList { expr, list, .. } => {
                self.expr(expr);
                for item in list {
                    self.expr(item);
                }
            },
            ast::Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            },
            ast::Expr::Overlaps { s1, e1, s2, e2 } => {
                for e in [s1, e1, s2, e2] {
                    self.expr(e);
                }
            },
            ast::Expr::Like { expr, pattern, .. }
            | ast::Expr::SimilarTo { expr, pattern, .. }
            | ast::Expr::RegexMatch { expr, pattern, .. } => {
                self.expr(expr);
                self.expr(pattern);
            },
            ast::Expr::Case {
                operand,
                branches,
                default,
            } => {
                self.opt(operand.as_deref());
                for branch in branches {
                    self.expr(&branch.when);
                    self.expr(&branch.then);
                }
                self.opt(default.as_deref());
            },
            ast::Expr::Coalesce(args)
            | ast::Expr::ScalarFunction { args, .. }
            | ast::Expr::FunctionCall { args, .. }
            | ast::Expr::SetReturning { args, .. }
            | ast::Expr::Row(args)
            | ast::Expr::ArrayLiteral(args) => {
                for arg in args {
                    self.expr(arg);
                }
            },
            ast::Expr::Aggregate { arg, filter, .. } => {
                self.opt(arg.as_deref());
                self.opt(filter.as_deref());
            },
            ast::Expr::Encrypt { value, key } | ast::Expr::Decrypt { value, key } => {
                self.expr(value);
                self.expr(key);
            },
            ast::Expr::ScalarSubquery(select)
            | ast::Expr::Exists {
                subquery: select, ..
            } => self.select(select),
            ast::Expr::InSubquery { expr, subquery, .. }
            | ast::Expr::QuantifiedComparison { expr, subquery, .. } => {
                self.expr(expr);
                self.select(subquery);
            },
            ast::Expr::QuantifiedArray { expr, array, .. } => {
                self.expr(expr);
                self.expr(array);
            },
            ast::Expr::Subscript { base, index } => {
                self.expr(base);
                self.expr(index);
            },
            ast::Expr::ArraySlice { base, lower, upper } => {
                self.expr(base);
                for bound in [lower, upper].into_iter().flatten() {
                    self.expr(bound);
                }
            },
            ast::Expr::WindowFunction(wf) => {
                for e in wf.args.iter().chain(&wf.partition) {
                    self.expr(e);
                }
                self.order_by(&wf.order);
                self.opt(wf.filter.as_deref());
                if let Some(frame) = &wf.frame {
                    self.window_bound(&frame.start);
                    if let Some(end) = &frame.end {
                        self.window_bound(end);
                    }
                }
            },
            ast::Expr::WithinGroup(wg) => {
                for arg in &wg.args {
                    self.expr(arg);
                }
                self.order_by(&wg.order_by);
            },
        }
    }
}
