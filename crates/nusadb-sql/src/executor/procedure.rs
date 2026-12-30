//! Stored procedures + `CALL`.
//!
//! A procedure is a named block of one or more `;`-separated SQL data statements, persisted in an
//! engine-scoped `nusadb_procedures` catalog (view/policy/trigger system-table pattern — no storage
//! spine change). Statements reference the call arguments positionally as `$1`..`$n`, reusing the
//! prepared-statement parameter machinery ([`crate::params`]); `CALL` binds the arguments and runs
//! each statement in sequence, re-entrantly, in the caller's transaction. A thread-local depth guard
//! bounds (possibly mutual) recursive calls.
//!
//! A procedure lives in a schema, `(schema, name)` unique; an unqualified `CALL` resolves through
//! the `search_path`.
//!
//! A NusaScript (`BEGIN … END`) body may also reference the `IN` parameters by name (the names are
//! stored in the catalog and seeded into the interpreter's variable environment), so `FOR i IN lo TO
//! hi` works as well as the positional `$1`..`$n`. A plain linear-SQL body keeps positional binding.
#![allow(clippy::wildcard_imports)]

use super::*;
use crate::planner::{CallPlan, CreateProcedurePlan, DropProcedurePlan, RoutineParam};

/// Engine-scoped system catalog of procedure definitions:
/// `(name, in_param_count, out_params, param_names, body, schema, params)` text columns, each row
/// followed by `names` (see [`PROCEDURE_CATALOG_SCHEMA`]). `names` keeps the schemas of the search
/// path in force when the procedure was made, which its body's names are looked up in wherever it
/// is called, and what the names resolved to then ([`crate::analyzer::RoutineNames`]); a row
/// without it (an earlier release wrote it) is read as if made under the default path, with the
/// procedure's owner as `$user`.
/// `out_params` and `param_names` are comma-separated lists of the output (`OUT`, `INOUT`) and input
/// (`IN`, `INOUT`) parameter names; `params` lists every parameter in order with its mode and type
/// (see [`encode_params`]). Rows written before `schema` and `params` existed have five columns (a
/// procedure of the default schema whose input parameters come first, untyped), and rows written
/// before `param_names` existed have four (no input names, positional `$n` only).
// `pub(super)` so the rename guard can scan for bodies that name a column.
pub(super) const PROCEDURE_CATALOG: &str = "nusadb_procedures";

/// The eight-text-column shape a [`PROCEDURE_CATALOG`] row is written in: the seven declared
/// columns, then the record of what the body's names resolve through. The record is not a
/// declared column of the catalog, so a reader of the seven (an earlier release, a `SELECT` of the
/// catalog) passes over it.
const PROCEDURE_CATALOG_SCHEMA: [ColumnType; 8] = [ColumnType::Text; 8];

/// The seven-column schema of rows written before `names` was kept.
const PROCEDURE_CATALOG_SCHEMA_V7: [ColumnType; 7] = [ColumnType::Text; 7];

/// The five-column schema `(name, in_param_count, out_params, param_names, body)` of rows written
/// before `schema` and `params` were added.
const PROCEDURE_CATALOG_SCHEMA_V5: [ColumnType; 5] = [ColumnType::Text; 5];

/// The legacy four-column schema (`name, in_param_count, out_params, body`) of rows written before
/// the `param_names` column was added — still readable, with no `IN` parameter names.
const PROCEDURE_CATALOG_SCHEMA_V4: [ColumnType; 4] = [ColumnType::Text; 4];

/// Encode every parameter for the catalog: per parameter its mode (`i` for `IN`, `o` for `OUT`,
/// `b` for `INOUT`), then its name and its type name, each written as its byte length, a colon, and
/// the text.
fn encode_params(params: &[RoutineParam]) -> String {
    let mut out = String::new();
    for p in params {
        out.push(match p.mode {
            ast::ParamMode::In => 'i',
            ast::ParamMode::Out => 'o',
            ast::ParamMode::InOut => 'b',
        });
        for part in [p.name.clone(), super::ddl::type_name(p.ty)] {
            out.push_str(&part.len().to_string());
            out.push(':');
            out.push_str(&part);
        }
    }
    out
}

/// Decode [`encode_params`]; `None` for text it did not write.
fn decode_params(text: &str) -> Option<Vec<StoredParam>> {
    fn part(rest: &mut &str) -> Option<String> {
        let (len, tail) = rest.split_once(':')?;
        let len: usize = len.parse().ok()?;
        let value = tail.get(..len)?;
        *rest = tail.get(len..)?;
        Some(value.to_owned())
    }
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(mode) = rest.chars().next() {
        rest = rest.get(1..)?;
        let mode = match mode {
            'i' => ast::ParamMode::In,
            'o' => ast::ParamMode::Out,
            'b' => ast::ParamMode::InOut,
            _ => return None,
        };
        let name = part(&mut rest)?;
        let ty = crate::parser::parse_column_type(&part(&mut rest)?).ok();
        out.push(StoredParam { name, ty, mode });
    }
    Some(out)
}

/// The seven declared columns of the catalog row `bytes`, decoded as `proc`, of whatever shape it
/// was written in: a record it holds is left off, and an older row gains `public` for its schema
/// and its parameters as it read them (untyped), so the row can be written back with a record.
///
/// # Errors
/// A row of no shape the catalog was ever written in.
fn declared_columns(bytes: &[u8], proc: &DecodedProc) -> Result<Vec<ast::Value>, Error> {
    if let Ok(mut row) = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA) {
        row.truncate(PROCEDURE_CATALOG_SCHEMA_V7.len());
        return Ok(row);
    }
    if let Ok(row) = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA_V7) {
        return Ok(row);
    }
    let mut row = if let Ok(row) = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA_V5) {
        row
    } else {
        // `(name, in_param_count, out_params, body)`: no parameter names.
        let mut row = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA_V4)?;
        row.insert(3, ast::Value::Text(String::new()));
        row
    };
    let mut params = String::new();
    for p in &proc.params {
        params.push(match p.mode {
            ast::ParamMode::In => 'i',
            ast::ParamMode::Out => 'o',
            ast::ParamMode::InOut => 'b',
        });
        let ty = p.ty.map(super::ddl::type_name).unwrap_or_default();
        for part in [p.name.as_str(), ty.as_str()] {
            params.push_str(&part.len().to_string());
            params.push(':');
            params.push_str(part);
        }
    }
    row.push(ast::Value::Text(nusadb_core::PUBLIC_SCHEMA.to_owned()));
    row.push(ast::Value::Text(params));
    Ok(row)
}

/// One parameter of a stored procedure; the type is `None` when the row predates types.
#[derive(Debug, Clone)]
pub(super) struct StoredParam {
    pub(super) name: String,
    pub(super) ty: Option<ColumnType>,
    pub(super) mode: ast::ParamMode,
}

/// `CREATE [OR REPLACE] PROCEDURE ...`: persist the definition in its schema. Without `OR
/// REPLACE`, a procedure of the same name in that schema is an error.
pub(super) fn run_create_procedure(
    plan: &CreateProcedurePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if !super::function::schema_exists(engine, &plan.schema)? {
        return Err(Error::SchemaNotFound {
            name: plan.schema.clone(),
        });
    }
    let key = super::function::routine_key(&plan.schema, &plan.name);
    let replacing = load_procedure(engine, txn, &plan.schema, &plan.name)?.is_some();
    if replacing {
        if !plan.or_replace {
            return Err(Error::ProcedureExists { name: key });
        }
        super::ownership::require(engine, txn, ast::ObjectKind::Procedure, &key, "replace")?;
    } else {
        super::ambiguous_keys::refuse_dotted_name("procedure", Some(&plan.schema), &plan.name)?;
        super::ownership::require_key_free(engine, txn, ast::ObjectKind::Procedure, &key)?;
    }
    let cat = ensure_procedure_catalog(engine, txn)?;
    delete_procedure_row(engine, txn, &plan.schema, &plan.name)?;
    let row = [
        ast::Value::Text(plan.name.clone()),
        ast::Value::Text(plan.param_count.to_string()),
        ast::Value::Text(plan.out_params.join(",")),
        ast::Value::Text(super::function::encode_param_names(&plan.param_names)),
        ast::Value::Text(plan.body.clone()),
        ast::Value::Text(plan.schema.clone()),
        ast::Value::Text(encode_params(&plan.params)),
        ast::Value::Text(
            super::function::kept_names(
                engine,
                txn,
                &plan.names,
                &super::session_ctx::current_user(),
                &plan.body,
                Some(&format!(
                    "procedure {}()",
                    crate::analyzer::qualified_display(&plan.schema, &plan.name)
                )),
            )?
            .encode(),
        ),
    ];
    engine.insert(txn, cat, &row::encode(&row, &PROCEDURE_CATALOG_SCHEMA)?)?;
    if !replacing {
        super::ownership::record(engine, txn, ast::ObjectKind::Procedure, &key)?;
    }
    Ok(ExecutionResult::ProcedureCreated)
}

/// `DROP PROCEDURE [IF EXISTS] name [(types)] [, ...]`.
pub(super) fn run_drop_procedure(
    plan: &DropProcedurePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    for target in &plan.routines {
        let found = match (&target.schema, &target.written_schema) {
            (Some(schema), _) => load_procedure(engine, txn, schema, &target.name)?,
            (None, Some(_)) => None,
            (None, None) => resolve_procedure(engine, txn, &target.name)?,
        };
        let Some(found) = found.filter(|p| {
            super::function::ListedSignature::of_target(target)
                .matches(&p.input_types(), Some(&p.param_types()))
        }) else {
            if let Some(schema) = &target.written_schema
                && !super::function::schema_exists(engine, schema)?
            {
                if plan.if_exists {
                    crate::notice::skipped_missing(&format!("schema \"{schema}\""));
                    continue;
                }
                return Err(Error::SchemaNotFound {
                    name: schema.clone(),
                });
            }
            let display = super::function::routine_display(target);
            if plan.if_exists {
                crate::notice::skipped_missing(&format!("procedure {display}"));
                continue;
            }
            return Err(Error::ProcedureNotFound { name: display });
        };
        let key = super::function::routine_key(&found.schema, &found.name);
        super::ownership::require(engine, txn, ast::ObjectKind::Procedure, &key, "drop")?;
        // A routine or a trigger action that calls it by its qualified name refuses the drop.
        super::drop_deps::refuse_if_named(
            engine,
            txn,
            super::drop_deps::Kind::Procedure,
            &found.schema,
            &found.name,
            &format!("procedure {key}()"),
        )?;
        delete_procedure_row(engine, txn, &found.schema, &found.name)?;
        super::comment::forget(engine, txn, &super::comment::procedure_key(&key))?;
        super::ownership::forget(engine, txn, ast::ObjectKind::Procedure, &key)?;
    }
    Ok(ExecutionResult::ProcedureDropped)
}

/// `CALL name(args)`: an argument for every parameter, `NULL` (or any value) for an `OUT` one.
/// The input arguments (`IN`, `INOUT`) bind the body's parameters, by name and as `$1..$n`, and the
/// body runs in the caller's transaction, once the stack check lets it. The output parameters
/// (`OUT`, `INOUT`) come back as one row named after them: a NusaScript body's final values of
/// them, a SQL body's first row of its last statement.
pub(super) fn run_call(
    plan: &CallPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    crate::stack::check()?;
    let found = match &plan.schema {
        Some(schema) => load_procedure(engine, txn, schema, &plan.name)?,
        None => resolve_procedure(engine, txn, &plan.name)?,
    };
    let Some(proc) = found else {
        if let Some(schema) = &plan.schema
            && !super::function::schema_exists(engine, schema)?
        {
            return Err(Error::SchemaNotFound {
                name: schema.clone(),
            });
        }
        return Err(Error::ProcedureNotFound {
            name: plan.name.clone(),
        });
    };
    if plan.args.len() != proc.params.len() {
        return Err(Error::ProcedureArgCount {
            name: plan.name.clone(),
            expected: proc.params.len(),
            found: plan.args.len(),
        });
    }
    let mut inputs = Vec::with_capacity(proc.param_count);
    let mut input_names = Vec::with_capacity(proc.param_count);
    for (param, arg) in proc.params.iter().zip(&plan.args) {
        if param.mode.is_input() {
            inputs.push(match param.ty {
                Some(ty) => super::eval::cast_value(arg.clone(), unconstrained(ty))?,
                None => arg.clone(),
            });
            input_names.push(param.name.clone());
        }
    }
    let outputs: Vec<&StoredParam> = proc.params.iter().filter(|p| p.mode.is_output()).collect();
    // The body's names resolve by the procedure's record, wherever it is called from, and then in
    // the session's temporary schema, for a temporary table the body makes.
    let body = super::function::RunningBody {
        names: std::sync::Arc::new(proc.names(engine, txn)?),
        label: format!(
            "procedure {}()",
            crate::analyzer::qualified_display(&proc.schema, &proc.name)
        )
        .into(),
        made: std::rc::Rc::default(),
        protected: super::function::RunningBody::call_is_protected(false),
    };
    body.refuse_frozen()?;
    let values = super::function::running_body(Some(body), || {
        call_body(&proc, &inputs, &input_names, &outputs, engine, txn)
    })?;
    let mut columns = Vec::with_capacity(outputs.len());
    let mut row = Vec::with_capacity(outputs.len());
    for (param, value) in outputs.iter().zip(values) {
        columns.push(param.name.clone());
        row.push(match param.ty {
            Some(ty) => super::eval::cast_value(value, unconstrained(ty))?,
            None => value,
        });
    }
    Ok(call_result(columns, row))
}

/// Run the body of `proc` with its input parameters bound to `inputs` (named `input_names`) and
/// return the values of its `outputs`.
fn call_body(
    proc: &DecodedProc,
    inputs: &[ast::Value],
    input_names: &[String],
    outputs: &[&StoredParam],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<ast::Value>, Error> {
    Ok(if crate::parser::is_script(&proc.body) {
        // A NusaScript `BEGIN ... END` body: run the interpreter, then read back the output
        // parameters' final values from the variable environment.
        let block = crate::parser::parse_script(&proc.body)?;
        let env = super::script::run_block(&block, inputs, input_names, engine, txn)?;
        outputs
            .iter()
            .map(|p| env.get(&p.name).cloned().unwrap_or(ast::Value::Null))
            .collect()
    } else {
        // A plain sequence of SQL statements: bind the parameters and run each in order.
        let mut last = None;
        for stmt in crate::parser::parse_statements(&proc.body)? {
            let logical = analyze_body_statement(&stmt, inputs, input_names, engine, txn)?;
            last = Some(super::dispatch_routine_statement(
                crate::plan(logical),
                engine,
                txn,
            )?);
        }
        if outputs.is_empty() {
            Vec::new()
        } else {
            last_row(last, outputs.len())?
        }
    })
}

/// `ty` without the length, precision or scale it is declared with: a parameter's value keeps its
/// own, as the reference does.
const fn unconstrained(ty: ColumnType) -> ColumnType {
    match ty {
        ColumnType::Numeric { .. } => ColumnType::Numeric {
            precision: 0,
            scale: 0,
        },
        ColumnType::VarChar(_) | ColumnType::Char(_) => ColumnType::Text,
        ColumnType::Bit(_) | ColumnType::VarBit(_) => ColumnType::VarBit(None),
        other => other,
    }
}

/// Analyze one statement of a SQL procedure body with its input parameters bound: `$n`
/// positionally, and an identifier naming a parameter once it is not a column the statement can
/// read (a column of that name wins).
fn analyze_body_statement(
    stmt: &ast::Statement,
    inputs: &[ast::Value],
    names: &[String],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<crate::planner::LogicalPlan, Error> {
    let mut bound: Vec<(String, usize)> = Vec::new();
    loop {
        let substituted = crate::params::substitute_named_values(stmt.clone(), inputs, &bound)?;
        match super::analyze_routine_statement(substituted, engine, txn) {
            Err(Error::ColumnNotFound { column, .. } | Error::UndefinedColumn(column))
                if !bound.iter().any(|(name, _)| *name == column) =>
            {
                let Some(index) = names.iter().position(|name| *name == column) else {
                    return Err(Error::UndefinedColumn(column));
                };
                bound.push((column, index));
            },
            outcome => return outcome,
        }
    }
}

/// The output values of a SQL procedure body: the first row of its last statement.
fn last_row(last: Option<ExecutionResult>, outputs: usize) -> Result<Vec<ast::Value>, Error> {
    let Some(ExecutionResult::Rows { rows, .. }) = last else {
        return Err(Error::Coded {
            message: "the last statement of a procedure with output parameters must return a row"
                .to_owned(),
            sqlstate: "42P13",
        });
    };
    let Some(row) = rows.into_iter().next() else {
        return Err(Error::Coded {
            message: "procedure returned null record".to_owned(),
            sqlstate: "XX000",
        });
    };
    if row.len() != outputs {
        return Err(Error::Coded {
            message: format!(
                "the last statement of the procedure returns {} column(s), but it has {outputs} \
                 output parameter(s)",
                row.len()
            ),
            sqlstate: "42P13",
        });
    }
    Ok(row)
}

/// Run an anonymous `DO` block: the same body grammar as a procedure, executed once with no
/// parameters. A NusaScript `BEGIN ... END` body runs through the interpreter; a plain statement
/// sequence runs each statement in order. Produces no result rows.
pub(super) fn run_do(
    body: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    crate::stack::check()?;
    if crate::parser::is_script(body) {
        let block = crate::parser::parse_script(body)?;
        super::script::run_block(&block, &[], &[], engine, txn)?;
    } else {
        for stmt in crate::parser::parse_statements(body)? {
            let logical = super::analyze_routine_statement(stmt, engine, txn)?;
            super::dispatch_routine_statement(crate::plan(logical), engine, txn)?;
        }
    }
    Ok(ExecutionResult::ProcedureCalled)
}

/// The result of a `CALL`: a one-row result of the `OUT` parameters, or `ProcedureCalled` when there
/// are none.
fn call_result(out_params: Vec<String>, values: Vec<ast::Value>) -> ExecutionResult {
    if out_params.is_empty() {
        ExecutionResult::ProcedureCalled
    } else {
        ExecutionResult::Rows {
            columns: out_params,
            rows: vec![values],
            command: RowsCommand::Select,
        }
    }
}

/// Look up the procedure catalog, creating it (lazily) if it does not exist yet.
fn ensure_procedure_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? {
        return Ok(schema.id);
    }
    let columns = [
        "name",
        "param_count",
        "out_params",
        "param_names",
        "body",
        "schema",
        "params",
    ]
    .into_iter()
    .map(|name| ColumnDef {
        name: name.to_owned(),
        ty: ColumnType::Text,
        nullable: false,
    })
    .collect();
    let def = TableDef {
        schema: "public".to_owned(),
        name: PROCEDURE_CATALOG.to_owned(),
        columns,
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// A decoded procedure-catalog row.
pub(super) struct DecodedProc {
    pub(super) schema: String,
    pub(super) name: String,
    /// The number of input parameters (`IN`, `INOUT`), which the body's `$1..$n` bind.
    pub(super) param_count: usize,
    /// Every parameter in order; for a row that predates the column, the input parameters
    /// (untyped) followed by the `OUT` ones.
    pub(super) params: Vec<StoredParam>,
    pub(super) body: String,
    /// What the body's names resolve through, as kept with it; `None` for a row without the
    /// record.
    record: Option<crate::analyzer::RoutineNames>,
    /// Whether the record is of the complete form, which the database's first open by this release
    /// leaves as it is ([`super::legacy_records`]).
    pub(super) complete: bool,
}

impl DecodedProc {
    /// What the body's names resolve through: the record the procedure keeps, with the schemas it
    /// may not trust shut off ([`super::function::trusted_names`]). A procedure an earlier release
    /// made that has no record yet is
    /// [`Frozen::Unchecked`](crate::analyzer::Frozen::Unchecked).
    ///
    /// # Errors
    /// Propagates storage errors.
    /// The names of its parameters, as its body reads them.
    pub(super) fn param_names(&self) -> Vec<String> {
        self.params.iter().map(|p| p.name.clone()).collect()
    }

    pub(super) fn names(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<crate::analyzer::RoutineNames, Error> {
        let Some(names) = &self.record else {
            return Ok(super::function::unchecked_names());
        };
        let of = crate::analyzer::RoutineOf::Procedure {
            schema: self.schema.clone(),
            name: self.name.clone(),
        };
        super::function::trusted_names(engine, txn, names.clone(), of)
    }

    /// The path the body's names are looked up in: the one the record keeps, or for a procedure an
    /// earlier release made, the default path read for its owner.
    ///
    /// # Errors
    /// Propagates storage errors.
    pub(super) fn kept_path(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Vec<String>, Error> {
        Ok(match &self.record {
            Some(names) => names.path.clone(),
            None => {
                super::function::default_routine_names(
                    engine,
                    txn,
                    ast::ObjectKind::Procedure,
                    &self.schema,
                    &self.name,
                )?
                .path
            },
        })
    }

    /// The record the procedure keeps of what its body's names resolve through, if it keeps one.
    pub(super) const fn record(&self) -> Option<&crate::analyzer::RoutineNames> {
        self.record.as_ref()
    }

    /// The recorded types of the input parameters, in order (`None` where none was recorded).
    pub(super) fn input_types(&self) -> Vec<Option<ColumnType>> {
        self.params
            .iter()
            .filter(|p| p.mode.is_input())
            .map(|p| p.ty)
            .collect()
    }

    /// The recorded types of every parameter, `OUT` ones too, in order.
    pub(super) fn param_types(&self) -> Vec<Option<ColumnType>> {
        self.params.iter().map(|p| p.ty).collect()
    }
}

/// The parameters of a row that predates the `params` column: its `IN` parameters, then its `OUT`
/// ones, none of them typed.
fn legacy_params(count: usize, names: &[String], outs: &[String]) -> Vec<StoredParam> {
    let mut params: Vec<StoredParam> = (0..count)
        .map(|i| StoredParam {
            name: names.get(i).cloned().unwrap_or_default(),
            ty: None,
            mode: ast::ParamMode::In,
        })
        .collect();
    params.extend(outs.iter().map(|name| StoredParam {
        name: name.clone(),
        ty: None,
        mode: ast::ParamMode::Out,
    }));
    params
}

/// Decode one procedure-catalog row, accepting the current eight-column shape and the seven-,
/// five- and four-column shapes written before it.
fn decode_procedure_row(bytes: &[u8]) -> Result<DecodedProc, Error> {
    if let Ok(row) = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(outs),
            ast::Value::Text(names),
            ast::Value::Text(body),
            ast::Value::Text(schema),
            ast::Value::Text(params),
            ast::Value::Text(record),
        ] = row.as_slice()
    {
        let param_count = count.parse::<usize>().unwrap_or(0);
        let out_params = super::function::decode_param_names(outs);
        let param_names = super::function::decode_param_names(names);
        let params = decode_params(params)
            .unwrap_or_else(|| legacy_params(param_count, &param_names, &out_params));
        return Ok(DecodedProc {
            schema: schema.clone(),
            name: name.clone(),
            param_count,
            params,
            body: body.clone(),
            record: crate::analyzer::RoutineNames::decode(record),
            complete: crate::analyzer::RoutineNames::is_complete(record),
        });
    }
    if let Ok(row) = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA_V7)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(outs),
            ast::Value::Text(names),
            ast::Value::Text(body),
            ast::Value::Text(schema),
            ast::Value::Text(params),
        ] = row.as_slice()
    {
        let param_count = count.parse::<usize>().unwrap_or(0);
        let out_params = super::function::decode_param_names(outs);
        let param_names = super::function::decode_param_names(names);
        let params = decode_params(params)
            .unwrap_or_else(|| legacy_params(param_count, &param_names, &out_params));
        return Ok(DecodedProc {
            schema: schema.clone(),
            name: name.clone(),
            param_count,
            params,
            body: body.clone(),
            record: None,
            complete: false,
        });
    }
    if let Ok(row) = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA_V5)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(outs),
            ast::Value::Text(names),
            ast::Value::Text(body),
        ] = row.as_slice()
    {
        let param_count = count.parse::<usize>().unwrap_or(0);
        let out_params = super::function::decode_param_names(outs);
        let param_names = super::function::decode_param_names(names);
        return Ok(DecodedProc {
            schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
            name: name.clone(),
            params: legacy_params(param_count, &param_names, &out_params),
            param_count,
            body: body.clone(),
            record: None,
            complete: false,
        });
    }
    let row = row::decode(bytes, &PROCEDURE_CATALOG_SCHEMA_V4)?;
    if let [
        ast::Value::Text(name),
        ast::Value::Text(count),
        ast::Value::Text(outs),
        ast::Value::Text(body),
    ] = row.as_slice()
    {
        let param_count = count.parse::<usize>().unwrap_or(0);
        let out_params = super::function::decode_param_names(outs);
        return Ok(DecodedProc {
            schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
            name: name.clone(),
            params: legacy_params(param_count, &[], &out_params),
            param_count,
            body: body.clone(),
            record: None,
            complete: false,
        });
    }
    Err(Error::Internal(
        "nusadb_procedures: unrecognised catalog row shape".to_owned(),
    ))
}

/// Every procedure, decoded, for `information_schema.routines`. Empty when the catalog does not
/// exist yet.
pub(super) fn all_procedures(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<DecodedProc>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        out.push(decode_procedure_row(&bytes)?);
    }
    Ok(out)
}

/// Every procedure as a [`super::function::RoutineSource`].
///
/// # Errors
/// Propagates storage and decode errors.
pub(super) fn all_procedure_sources(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<super::function::RoutineSource>, Error> {
    use super::function::{RecordText, RoutineSource};
    let Some(cat) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let Ok(mut row) = row::decode(&bytes, &PROCEDURE_CATALOG_SCHEMA)
            && row.len() == 8
            && row.iter().all(|v| matches!(v, ast::Value::Text(_)))
        {
            let mut take = |at: usize| match row.get_mut(at) {
                Some(ast::Value::Text(text)) => std::mem::take(text),
                _ => String::new(),
            };
            out.push(RoutineSource {
                name: take(0),
                body: take(4),
                schema: take(5),
                record: RecordText::Text(take(7)),
            });
            continue;
        }
        let p = decode_procedure_row(&bytes)?;
        let record = p.record().cloned().map(Box::new);
        out.push(RoutineSource {
            schema: p.schema,
            name: p.name,
            body: p.body,
            record: RecordText::Decoded(record),
        });
    }
    Ok(out)
}

/// Whether a procedure with routine key `key` exists.
pub(super) fn procedure_exists(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<bool, Error> {
    let (schema, name) = super::function::split_routine_key(key);
    Ok(load_procedure(engine, txn, schema, name)?.is_some())
}

/// The procedure `name` resolves to: the one of `schema` when given, else the one of the first
/// schema of `search_path` holding a procedure of the name.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_procedure_def(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: Option<&str>,
    search_path: &[String],
    name: &str,
) -> Result<Option<crate::analyzer::ProcedureDef>, Error> {
    let found = if let Some(schema) = schema {
        load_procedure(engine, txn, schema, name)?
    } else {
        let mut best: Option<(usize, DecodedProc)> = None;
        for proc in all_procedures(engine, txn)? {
            if proc.name != name {
                continue;
            }
            if let Some(rank) = search_path.iter().position(|s| *s == proc.schema)
                && best.as_ref().is_none_or(|(r, _)| rank < *r)
            {
                best = Some((rank, proc));
            }
        }
        best.map(|(_, proc)| proc)
    };
    Ok(found.map(|proc| crate::analyzer::ProcedureDef {
        schema: proc.schema,
        params: proc
            .params
            .into_iter()
            .map(|p| (p.name, p.mode, p.ty))
            .collect(),
    }))
}

/// The procedure `name` resolves to through the session's search path, for a statement whose
/// analysis left it unresolved.
fn resolve_procedure(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<DecodedProc>, Error> {
    let Some(found) = lookup_procedure_def(
        engine,
        txn,
        None,
        &super::function::session_routine_path(),
        name,
    )?
    else {
        return Ok(None);
    };
    load_procedure(engine, txn, &found.schema, name)
}

/// Fetch the procedure `name` of `schema`, decoded, or `None`.
pub(super) fn load_procedure(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Option<DecodedProc>, Error> {
    Ok(all_procedures(engine, txn)?
        .into_iter()
        .find(|p| p.schema == schema && p.name == name))
}

/// Keep for the procedure `name` of `schema` the path its body resolves through now, and what its
/// names resolve to through it now, as `ALTER PROCEDURE ... OWNER TO` does: the path it keeps, or
/// for a procedure an earlier release made, the default path read for its owner, who is the new
/// one by now. A row of a shape older than the
/// seven-column one is left as it is; it keeps resolving through the default path read for its
/// owner.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rebind_procedure(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? else {
        return Ok(());
    };
    let mut found = None;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let p = decode_procedure_row(&bytes)?;
        if p.schema == schema && p.name == name {
            found = Some((tid, bytes, p));
            break;
        }
    }
    drop(scan);
    let Some((tid, bytes, proc)) = found else {
        return Ok(());
    };
    let mut values = declared_columns(&bytes, &proc)?;
    let owner = crate::rbac::object_owner(
        engine,
        txn,
        ast::ObjectKind::Procedure,
        &super::function::routine_key(schema, name),
    )?;
    let path = proc.kept_path(engine, txn)?;
    let (bindings, reads) = crate::analyzer::script_body_bindings(
        &proc.body,
        &proc.param_names(),
        &path,
        &super::ExecCatalog::new(engine, txn),
    );
    let names = super::function::kept_names(
        engine,
        txn,
        &crate::analyzer::RoutineNames {
            bindings,
            path,
            qualified: reads.schemas.clone(),
            reads,
            ..Default::default()
        },
        &owner,
        &proc.body,
        None,
    )?;
    values.push(ast::Value::Text(names.encode()));
    engine.delete(txn, cat.id, tid)?;
    engine.insert(
        txn,
        cat.id,
        &row::encode(&values, &PROCEDURE_CATALOG_SCHEMA)?,
    )?;
    Ok(())
}

/// Give each procedure whose record is not complete its record (see [`super::legacy_records`]);
/// returns a line for each one left frozen, and, once this release has noted the database
/// (`revisited`), one for each sequence such a procedure reads.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn record_legacy_procedures(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
) -> Result<Vec<String>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut pending = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let p = decode_procedure_row(&bytes)?;
        if !p.complete {
            pending.push((tid, bytes, p));
        }
    }
    drop(scan);
    let catalog = super::ExecCatalog::new(engine, txn);
    let mut frozen = Vec::new();
    let total = pending.len();
    for (done, (tid, bytes, proc)) in pending.into_iter().enumerate() {
        super::legacy_records::note_progress("procedures", done, total);
        let mut values = declared_columns(&bytes, &proc)?;
        let legacy = super::legacy_records::Legacy {
            base: proc.record.clone(),
            default_path: proc.kept_path(engine, txn)?,
            text: &proc.body,
            parses: super::legacy_records::script_parses(&proc.body),
            label: format!(
                "procedure {}()",
                crate::analyzer::qualified_display(&proc.schema, &proc.name)
            ),
            owner: crate::rbac::object_owner(
                engine,
                txn,
                ast::ObjectKind::Procedure,
                &super::function::routine_key(&proc.schema, &proc.name),
            )?,
            home: Some(&proc.schema),
            revisited,
        };
        let (names, line) = super::legacy_records::completed(engine, txn, legacy, |path| {
            Ok(crate::analyzer::script_body_bindings(
                &proc.body,
                &proc.param_names(),
                path,
                &catalog,
            ))
        })?;
        frozen.extend(line);
        values.push(ast::Value::Text(names.encode()));
        super::legacy_records::rewrite_row(engine, txn, cat.id, tid, &values, |v| {
            row::encode(v, &PROCEDURE_CATALOG_SCHEMA)
        })?;
    }
    Ok(frozen)
}

/// Note `new` instead of `old` as the owner of each schema the record of a procedure noted `old`
/// for (see [`super::function::rename_owner_in_records`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rename_owner_in_records(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? else {
        return Ok(());
    };
    let mut renamed = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let Ok(row) = row::decode(&bytes, &PROCEDURE_CATALOG_SCHEMA)
            && let Some(ast::Value::Text(record)) = row.get(PROCEDURE_CATALOG_SCHEMA_V7.len())
            && let Some(record) = super::legacy_records::renamed_owner_record(record, old, new)
        {
            renamed.push((tid, row, record));
        }
    }
    drop(scan);
    for (tid, mut values, record) in renamed {
        values.truncate(PROCEDURE_CATALOG_SCHEMA_V7.len());
        values.push(ast::Value::Text(record));
        super::legacy_records::rewrite_row(engine, txn, cat.id, tid, &values, |v| {
            row::encode(v, &PROCEDURE_CATALOG_SCHEMA)
        })?;
    }
    Ok(())
}

/// Remove the procedure `name` of `schema`, returning whether one was deleted.
pub(super) fn delete_procedure_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PROCEDURE_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let p = decode_procedure_row(&bytes)?;
        if p.schema == schema && p.name == name {
            victims.push(tid);
        }
    }
    let deleted = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> ast::Value {
        ast::Value::Text(s.to_owned())
    }

    /// A row written by an earlier release decodes as a procedure of the default schema whose `IN`
    /// parameters come first, untyped, then its `OUT` ones; a current row keeps its schema and
    /// every parameter's mode and type.
    #[test]
    fn rows_of_every_shape_decode() {
        let four = row::encode(
            &[text("p4"), text("1"), text("r"), text("SELECT $1")],
            &PROCEDURE_CATALOG_SCHEMA_V4,
        )
        .expect("encode four-column row");
        let d = decode_procedure_row(&four).expect("decode four-column row");
        assert_eq!((d.schema.as_str(), d.name.as_str()), ("public", "p4"));
        let modes: Vec<ast::ParamMode> = d.params.iter().map(|p| p.mode).collect();
        assert_eq!(modes, vec![ast::ParamMode::In, ast::ParamMode::Out]);
        assert_eq!(d.params[1].name, "r");

        let five = row::encode(
            &[
                text("p5"),
                text("2"),
                text(""),
                text("a,b"),
                text("SELECT a"),
            ],
            &PROCEDURE_CATALOG_SCHEMA_V5,
        )
        .expect("encode five-column row");
        let d = decode_procedure_row(&five).expect("decode five-column row");
        assert_eq!(d.schema, "public");
        let names: Vec<&str> = d.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert!(d.params.iter().all(|p| p.ty.is_none()));

        let params = [
            RoutineParam {
                name: "a".to_owned(),
                ty: ColumnType::Int,
                mode: ast::ParamMode::In,
            },
            RoutineParam {
                name: "b".to_owned(),
                ty: ColumnType::Numeric {
                    precision: 10,
                    scale: 2,
                },
                mode: ast::ParamMode::InOut,
            },
            RoutineParam {
                name: "c".to_owned(),
                ty: ColumnType::Text,
                mode: ast::ParamMode::Out,
            },
        ];
        let seven = row::encode(
            &[
                text("p7"),
                text("2"),
                text("b,c"),
                text("a,b"),
                text("SELECT a, b"),
                text("app"),
                text(&encode_params(&params)),
            ],
            &PROCEDURE_CATALOG_SCHEMA_V7,
        )
        .expect("encode seven-column row");
        let d = decode_procedure_row(&seven).expect("decode seven-column row");
        assert_eq!((d.schema.as_str(), d.param_count), ("app", 2));
        let decoded: Vec<(String, Option<ColumnType>, ast::ParamMode)> = d
            .params
            .into_iter()
            .map(|p| (p.name, p.ty, p.mode))
            .collect();
        let expected: Vec<(String, Option<ColumnType>, ast::ParamMode)> = params
            .into_iter()
            .map(|p| (p.name, Some(p.ty), p.mode))
            .collect();
        assert_eq!(decoded, expected);
        // A release that predates the two columns reads the first five of a current row.
        let d = row::decode(&seven, &PROCEDURE_CATALOG_SCHEMA_V5).expect("read as five");
        assert_eq!(d.len(), 5);
        // The current row adds the routine's record, which a release that reads seven columns
        // passes over.
        let names = crate::analyzer::RoutineNames::default();
        let mut values = row::decode(&seven, &PROCEDURE_CATALOG_SCHEMA_V7).expect("seven");
        values.push(text(&names.encode()));
        let eight = row::encode(&values, &PROCEDURE_CATALOG_SCHEMA).expect("encode eight");
        let d = decode_procedure_row(&eight).expect("decode eight-column row");
        assert_eq!((d.name.as_str(), d.record), ("p7", Some(names)));
        assert_eq!(
            row::decode(&eight, &PROCEDURE_CATALOG_SCHEMA_V7)
                .map(|v| v.len())
                .ok(),
            Some(7)
        );
    }
}
