//! Analysis of a statement whose parameters have no values yet, to describe it.
//!
//! A client may ask what a prepared statement takes and returns before it binds any value. The
//! statement is analyzed with each `$n` standing for a `NULL` of its type: the type its `Parse`
//! declared, else the type the place it is used in gives it (the column it is compared with or
//! assigned to, the parameter of the routine it is passed to), which is recorded as the
//! parameter's type. A parameter nothing types reads as text and is reported untyped.

use std::cell::RefCell;

use nusadb_core::ColumnType;

thread_local! {
    /// The parameter types of the statement being described on this thread, declared or found so
    /// far; `None` outside a description.
    static PARAMS: RefCell<Option<Vec<Option<ColumnType>>>> = const { RefCell::new(None) };
}

/// Run `work`, the analysis of a statement described without values whose parameters are declared
/// as `declared`, and return with its result the type of each parameter.
pub(super) fn describing<R>(
    declared: Vec<Option<ColumnType>>,
    work: impl FnOnce() -> R,
) -> (R, Vec<Option<ColumnType>>) {
    /// Ends the description, also when `work` unwinds.
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            PARAMS.with(|cell| cell.replace(None));
        }
    }
    PARAMS.with(|cell| cell.replace(Some(declared)));
    let end = End;
    let result = work();
    let types = PARAMS
        .with(|cell| cell.borrow().clone())
        .unwrap_or_default();
    drop(end);
    (result, types)
}

/// Whether `$n+1` is a parameter of a statement being described that has no type yet.
pub(super) fn untyped_parameter(n: usize) -> bool {
    PARAMS.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|params| params.get(n).copied().flatten().is_none())
    })
}

/// The type `$n+1` takes in a statement being described, given the type `hint` the place it is
/// used in expects: its declared or earlier-found type, else `hint` (recorded), else text.
/// `None` outside a description, where a parameter must have been bound.
pub(super) fn parameter_type(n: usize, hint: Option<ColumnType>) -> Option<ColumnType> {
    PARAMS.with(|cell| {
        let mut cell = cell.borrow_mut();
        let params = cell.as_mut()?;
        if params.len() <= n {
            params.resize(n + 1, None);
        }
        let slot = params.get_mut(n)?;
        if slot.is_none() {
            *slot = hint;
        }
        Some(slot.unwrap_or(ColumnType::Text))
    })
}
