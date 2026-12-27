//! Every relation a statement of a routine body names, found from its syntax alone.
//!
//! The analysis of a statement stops at the first name it cannot resolve, so the relations it
//! reaches are not all the statement names. [`Scrub`] walks the statement instead: it collects each
//! relation written where a table or view stands (`FROM`, `JOIN`, the target of `INSERT`, `UPDATE`,
//! `DELETE` and `MERGE`, in every subquery), leaving out the names of the common table expressions
//! in scope, and replaces each reference to a name the routine scopes itself (a parameter, a
//! variable, a field of `NEW` or `OLD`) with `NULL`, the way the routine binds it to a value when it
//! runs, so the analysis that follows goes past it.

use std::collections::HashSet;

use crate::ast;

/// A walk over a statement of a routine body (see the module docs).
pub(super) struct Scrub<'a> {
    /// The names the routine scopes: a column reference of one of them, or a qualified reference
    /// whose qualifier is one of them, is a value of the routine, not a column.
    vars: &'a HashSet<String>,
    /// Whether a positional parameter (`$1`) is replaced with `NULL` too.
    params: bool,
    /// The common table expressions in scope, innermost last.
    ctes: Vec<String>,
    /// The relations found, as `(schema written, name)`, each once.
    pub(super) relations: Vec<(Option<String>, String)>,
}

impl<'a> Scrub<'a> {
    /// A walk replacing references to `vars`, and positional parameters when `params`.
    pub(super) const fn new(vars: &'a HashSet<String>, params: bool) -> Self {
        Self {
            vars,
            params,
            ctes: Vec::new(),
            relations: Vec::new(),
        }
    }

    /// Note the relation `name`, of `schema` when one is written, unless it is a common table
    /// expression in scope.
    fn relation(&mut self, schema: Option<&String>, name: &str) {
        if name.is_empty() || (schema.is_none() && self.ctes.iter().any(|c| c == name)) {
            return;
        }
        let entry = (schema.cloned(), name.to_owned());
        if !self.relations.contains(&entry) {
            self.relations.push(entry);
        }
    }

    /// Walk `stmt`.
    pub(super) fn statement(&mut self, stmt: &mut ast::Statement) {
        crate::stack::grow_if_short(move || self.statement_step(stmt));
    }

    /// [`Self::statement`], with the stack to go on with.
    #[allow(
        clippy::too_many_lines,
        reason = "one exhaustive match over every statement kind, so a new kind is walked or named"
    )]
    fn statement_step(&mut self, stmt: &mut ast::Statement) {
        match stmt {
            ast::Statement::Select(select) => self.select(select),
            ast::Statement::SetOperation(set) => {
                let depth = self.ctes.len();
                self.with(&mut set.with);
                self.set_body(&mut set.body);
                for order in &mut set.order_by {
                    self.expr(&mut order.expr);
                }
                self.ctes.truncate(depth);
            },
            ast::Statement::Insert(insert) => {
                self.relation(insert.schema.as_ref(), &insert.table);
                match &mut insert.source {
                    ast::InsertSource::Values(rows) => {
                        for cell in rows.iter_mut().flatten().flatten() {
                            self.expr(cell);
                        }
                    },
                    ast::InsertSource::Select(select) => self.select(select),
                    ast::InsertSource::DefaultValues => {},
                }
                if let Some(ast::OnConflict {
                    action:
                        ast::ConflictAction::DoUpdate {
                            assignments,
                            filter,
                        },
                    ..
                }) = &mut insert.on_conflict
                {
                    self.assignments(assignments);
                    self.opt(filter.as_mut());
                }
                self.items(&mut insert.returning);
            },
            ast::Statement::Update(update) => {
                self.relation(update.schema.as_ref(), &update.table);
                self.assignments(&mut update.assignments);
                self.from(update.from.as_mut());
                self.opt(update.filter.as_mut());
                self.items(&mut update.returning);
            },
            ast::Statement::Delete(delete) => {
                self.relation(delete.schema.as_ref(), &delete.table);
                self.from(delete.using.as_mut());
                self.opt(delete.filter.as_mut());
                self.items(&mut delete.returning);
            },
            ast::Statement::Merge(merge) => {
                self.table_ref(&mut merge.target);
                self.table_ref(&mut merge.source);
                self.expr(&mut merge.on);
                for when in &mut merge.whens {
                    match when {
                        ast::MergeWhen::Matched { pred, action }
                        | ast::MergeWhen::NotMatchedBySource { pred, action } => {
                            self.opt(pred.as_mut());
                            if let ast::MatchedAction::Update { assignments } = action {
                                self.assignments(assignments);
                            }
                        },
                        ast::MergeWhen::NotMatched { pred, insert } => {
                            self.opt(pred.as_mut());
                            for value in &mut insert.values {
                                self.expr(value);
                            }
                        },
                    }
                }
            },
            ast::Statement::CreateTableAs(create) => self.select(&mut create.query),
            ast::Statement::Call(call) => {
                for arg in &mut call.args {
                    self.expr(arg);
                }
            },
            ast::Statement::CreateView(view) => self.select(&mut view.query),
            ast::Statement::CreateTable(create) => {
                if let Some(source) = &create.like_source {
                    self.written_relation(&source.clone());
                }
                for constraint in &create.constraints {
                    if let ast::TableConstraint::ForeignKey { foreign_table, .. } = constraint {
                        self.written_relation(&foreign_table.clone());
                    }
                }
            },
            ast::Statement::Truncate(truncate) => {
                self.relation(truncate.schema.as_ref(), &truncate.name);
            },
            ast::Statement::Copy(copy) => match &mut copy.query {
                Some(query) => self.select(query),
                None => self.relation(copy.schema.as_ref(), &copy.table),
            },
            ast::Statement::RefreshMaterializedView { schema, name } => {
                self.relation(schema.as_ref(), name);
            },
            ast::Statement::LockTable { tables, .. } => {
                for table in tables.clone() {
                    self.written_relation(&table);
                }
            },
            ast::Statement::DeclareCursor(cursor) => self.select(&mut cursor.query),
            ast::Statement::Explain(inner, _)
            | ast::Statement::Prepare {
                statement: inner, ..
            } => {
                self.statement(inner);
            },
            ast::Statement::Batch(statements) => {
                for inner in statements {
                    self.statement(inner);
                }
            },
            // Each kind below names no relation a call reads or writes rows of, or names one only
            // as what it defines, alters or drops. Listing every kind keeps a new one from being
            // passed over unseen.
            ast::Statement::DropTable(_)
            | ast::Statement::CreateIndex(_)
            | ast::Statement::DropIndex(_)
            | ast::Statement::AlterTable(_)
            | ast::Statement::DropView(_)
            | ast::Statement::CreateEnum(_)
            | ast::Statement::DropType(_)
            | ast::Statement::CreateComposite(_)
            | ast::Statement::CreateDomain(_)
            | ast::Statement::DropDomain(_)
            | ast::Statement::AlterOwner(_)
            | ast::Statement::CreateTrigger(_)
            | ast::Statement::DropTrigger(_)
            | ast::Statement::AlterTrigger(_)
            | ast::Statement::CreateProcedure(_)
            | ast::Statement::DropProcedure(_)
            | ast::Statement::Do(_)
            | ast::Statement::CreateFunction(_)
            | ast::Statement::DropFunction(_)
            | ast::Statement::CreatePolicy(_)
            | ast::Statement::DropPolicy(_)
            | ast::Statement::AlterPolicy(_)
            | ast::Statement::RenamePolicy(_)
            | ast::Statement::Grant(_)
            | ast::Statement::Revoke(_)
            | ast::Statement::GrantRole(_)
            | ast::Statement::RevokeRole(_)
            | ast::Statement::CreateRole(_)
            | ast::Statement::DropRole(_)
            | ast::Statement::AlterRole(_)
            | ast::Statement::RenameRole(_)
            | ast::Statement::SetRole(_)
            | ast::Statement::CreateSchema(_)
            | ast::Statement::DropSchema(_)
            | ast::Statement::CreateDatabase(_)
            | ast::Statement::DropDatabase(_)
            | ast::Statement::AlterDatabase(_)
            | ast::Statement::CreateExtension { .. }
            | ast::Statement::CreateSequence(_)
            | ast::Statement::AlterSequence(_)
            | ast::Statement::DropSequence(_)
            | ast::Statement::BeginTransaction(_)
            | ast::Statement::Commit { .. }
            | ast::Statement::Rollback { .. }
            | ast::Statement::Savepoint(_)
            | ast::Statement::RollbackToSavepoint(_)
            | ast::Statement::ReleaseSavepoint(_)
            | ast::Statement::PrepareTransaction(_)
            | ast::Statement::CommitPrepared(_)
            | ast::Statement::RollbackPrepared(_)
            | ast::Statement::SetTransaction(_)
            | ast::Statement::SetSessionCharacteristics(_)
            | ast::Statement::Listen(_)
            | ast::Statement::Unlisten(_)
            | ast::Statement::Notify { .. }
            | ast::Statement::SetVariable(_)
            | ast::Statement::Show(_)
            | ast::Statement::ShowTables
            | ast::Statement::ShowColumns(..)
            | ast::Statement::Vacuum { .. }
            | ast::Statement::Reindex(_)
            | ast::Statement::Cluster
            | ast::Statement::Checkpoint
            | ast::Statement::Analyze(_)
            | ast::Statement::Execute { .. }
            | ast::Statement::Deallocate(_)
            | ast::Statement::CommentOn(_)
            | ast::Statement::AlterViewSecurity(_)
            | ast::Statement::FetchCursor(_)
            | ast::Statement::CloseCursor(_)
            | ast::Statement::SetConstraints(_) => {},
        }
    }

    /// [`Self::relation`] for a relation name kept as written text, qualified or not.
    fn written_relation(&mut self, text: &str) {
        let (schema, name) = super::split_qualified(text);
        self.relation(schema.map(str::to_owned).as_ref(), name);
    }

    /// Bring the common table expressions `with` into scope, walking each body; the caller drops
    /// them from scope when the query ends.
    fn with(&mut self, with: &mut [ast::Cte]) {
        for cte in with.iter_mut() {
            // A recursive one names itself in its body.
            if cte.recursive {
                self.ctes.push(cte.name.clone());
            }
            match &mut cte.body {
                ast::CteBody::Query(body) => self.set_body(body),
                ast::CteBody::Modifying(stmt) => self.statement(stmt),
            }
            self.ctes.push(cte.name.clone());
        }
    }

    fn set_body(&mut self, body: &mut ast::SelectBody) {
        crate::stack::grow_if_short(move || match body {
            ast::SelectBody::Select(select) => self.select(select),
            ast::SelectBody::SetOp { left, right, .. } => {
                self.set_body(left);
                self.set_body(right);
            },
        });
    }

    fn select(&mut self, select: &mut ast::Select) {
        let depth = self.ctes.len();
        self.with(&mut select.with);
        if let Some(ast::Distinct::On(exprs)) = &mut select.distinct {
            for expr in exprs {
                self.expr(expr);
            }
        }
        self.items(&mut select.projection);
        self.from(select.from.as_mut());
        self.opt(select.filter.as_mut());
        match &mut select.group_by {
            ast::GroupBy::Expressions(keys) => {
                for key in keys {
                    self.expr(key);
                }
            },
            ast::GroupBy::Rollup(sets)
            | ast::GroupBy::Cube(sets)
            | ast::GroupBy::GroupingSets(sets) => {
                for expr in sets.iter_mut().flatten() {
                    self.expr(expr);
                }
            },
        }
        self.opt(select.having.as_mut());
        for order in &mut select.order_by {
            self.expr(&mut order.expr);
        }
        self.ctes.truncate(depth);
    }

    fn from(&mut self, from: Option<&mut ast::FromClause>) {
        if let Some(from) = from {
            self.table_ref(&mut from.base);
            for join in &mut from.joins {
                self.table_ref(&mut join.table);
                if let ast::JoinCondition::On(expr) = &mut join.condition {
                    self.expr(expr);
                }
            }
        }
    }

    fn table_ref(&mut self, table: &mut ast::TableRef) {
        let derived = table.subquery.is_some() || table.values.is_some() || table.set_op.is_some();
        if let Some(subquery) = &mut table.subquery {
            self.select(subquery);
        }
        if let Some(values) = &mut table.values {
            for cell in values.iter_mut().flatten() {
                self.expr(cell);
            }
        }
        if let Some(set_op) = &mut table.set_op {
            let depth = self.ctes.len();
            self.with(&mut set_op.with);
            self.set_body(&mut set_op.body);
            self.ctes.truncate(depth);
        }
        if !derived {
            self.relation(table.schema.as_ref(), &table.name);
        }
    }

    fn assignments(&mut self, assignments: &mut [ast::Assignment]) {
        for assignment in assignments {
            self.opt(assignment.value.as_mut());
        }
    }

    fn items(&mut self, items: &mut [ast::SelectItem]) {
        for item in items {
            if let ast::SelectItem::Expr { expr, .. } = item {
                self.expr(expr);
            }
        }
    }

    fn opt(&mut self, expr: Option<&mut ast::Expr>) {
        if let Some(expr) = expr {
            self.expr(expr);
        }
    }

    /// Walk `expr`.
    pub(super) fn expr(&mut self, expr: &mut ast::Expr) {
        crate::stack::grow_if_short(move || self.expr_step(expr));
    }

    /// [`Self::expr`], with the stack to go on with.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per expression form, kept together so a new form is not missed"
    )]
    fn expr_step(&mut self, expr: &mut ast::Expr) {
        let null = || ast::Expr::Literal(ast::Value::Null);
        match expr {
            ast::Expr::Column(name) => {
                if self.vars.contains(name.as_str()) {
                    *expr = null();
                }
            },
            ast::Expr::QualifiedColumn { table, .. } => {
                if self.vars.contains(table.as_str()) {
                    *expr = null();
                }
            },
            ast::Expr::Parameter(_) => {
                if self.params {
                    *expr = null();
                }
            },
            ast::Expr::Literal(_) | ast::Expr::Spliced(_) => {},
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
                self.opt(operand.as_deref_mut());
                for branch in branches {
                    self.expr(&mut branch.when);
                    self.expr(&mut branch.then);
                }
                self.opt(default.as_deref_mut());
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
            ast::Expr::Aggregate {
                arg,
                filter,
                separator,
                arg2,
                order_by,
                ..
            } => {
                self.opt(arg.as_deref_mut());
                self.opt(filter.as_deref_mut());
                self.opt(separator.as_deref_mut());
                self.opt(arg2.as_deref_mut());
                for order in order_by {
                    self.expr(&mut order.expr);
                }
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
                for arg in &mut wf.args {
                    self.expr(arg);
                }
                for partition in &mut wf.partition {
                    self.expr(partition);
                }
                for order in &mut wf.order {
                    self.expr(&mut order.expr);
                }
                if let Some(frame) = &mut wf.frame {
                    for bound in std::iter::once(&mut frame.start).chain(frame.end.as_mut()) {
                        if let ast::WindowFrameBound::Preceding(offset)
                        | ast::WindowFrameBound::Following(offset) = bound
                        {
                            self.expr(offset);
                        }
                    }
                }
                self.opt(wf.filter.as_deref_mut());
            },
            ast::Expr::WithinGroup(wg) => {
                for arg in &mut wg.args {
                    self.expr(arg);
                }
                for order in &mut wg.order_by {
                    self.expr(&mut order.expr);
                }
            },
        }
    }
}

/// Resolve the relation `name` (of `schema` when one is written) the way a statement of the body
/// being recorded does, so it is bound to what it finds or noted as found nowhere, as a statement
/// that reads rows notes it ([`super::BodyReads`]).
pub(super) fn touch(schema: Option<&str>, name: &str, catalog: &dyn super::Catalog) {
    super::reading_rows(true, || match schema {
        Some(schema) => {
            let _ = catalog.lookup_table_in(schema, name);
        },
        None => {
            if let Some(schema) = catalog.bound_relation(name) {
                super::note_binding(|names| names.bind_relation(name, &schema));
                let _ = catalog.lookup_table_in(&schema, name);
            }
        },
    });
}
