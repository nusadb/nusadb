//! A list of constants in `IN` held as a set, so testing a value against it costs about the same
//! whatever the length of the list.
//!
//! `x IN (c1, c2, ...)` compares `x` with each member in turn (the executor's `compare`). For a list
//! of constants that is the same work for every row, and it grows with the list: five hundred
//! members cost five hundred comparisons per row. A [`ConstSet`] is built once from the list, when
//! the expression is built, and answers the test with one lookup.
//!
//! The answer is exactly the one the comparisons give. Every member that is not `NULL` must be the
//! same kind of value, of a kind whose equality is equality of its contents (integers, text,
//! `bytea`, `uuid`, the date and time kinds that are a plain count, `bool`, `macaddr`), so two
//! members are equal exactly when the set holds them as one. A value of any other kind (an integer
//! tested against a list of `numeric` members, say) is not looked up: the caller compares it with
//! each member as before. `NULL` keeps its meaning: a `NULL` tested is `NULL`, and a value found in
//! no member is `NULL` when the list has a `NULL` member, else not found.

use std::collections::HashSet;
use std::mem::Discriminant;
use std::sync::Arc;

use crate::ast;
use crate::planner::{TypedExpr, TypedExprKind};

/// The fewest members a list needs to be held as a set: below it, comparing with each member is
/// as cheap as a lookup.
const MIN_MEMBERS: usize = 8;

/// The constant members of an `IN` list as a set (see the module docs). Cloning shares it.
#[derive(Clone)]
pub struct ConstSet(Arc<Members>);

/// What a [`ConstSet`] holds.
struct Members {
    /// The members that are not `NULL`.
    keys: Keys,
    /// Whether the list has a `NULL` member.
    has_null: bool,
}

/// The members that are not `NULL`, by kind.
enum Keys {
    /// Integer members.
    Int(HashSet<i64>),
    /// Members of one other kind (the discriminant), each as its index-key bytes, which are equal
    /// exactly when the values are.
    Encoded(Discriminant<ast::Value>, HashSet<Vec<u8>>),
}

impl ConstSet {
    /// The set of `list`'s members, or `None` when the list is short, has a member that is not a
    /// literal, or has members the set cannot hold exactly (see the module docs).
    pub(crate) fn of(list: &[TypedExpr]) -> Option<Self> {
        if list.len() < MIN_MEMBERS {
            return None;
        }
        let mut has_null = false;
        let mut values: Vec<&ast::Value> = Vec::with_capacity(list.len());
        for item in list {
            match &item.kind {
                TypedExprKind::Literal(ast::Value::Null) => has_null = true,
                TypedExprKind::Literal(value) => values.push(value),
                _ => return None,
            }
        }
        let first = values.first()?;
        let kind = std::mem::discriminant(*first);
        if values.iter().any(|v| std::mem::discriminant(*v) != kind) {
            return None;
        }
        let keys = if matches!(first, ast::Value::Int(_)) {
            Keys::Int(
                values
                    .iter()
                    .filter_map(|v| match v {
                        ast::Value::Int(i) => Some(*i),
                        _ => None,
                    })
                    .collect(),
            )
        } else {
            if !held_by_contents(first) {
                return None;
            }
            let mut keys = HashSet::with_capacity(values.len());
            for value in values {
                keys.insert(super::index_key::encode_index_key(std::slice::from_ref(value)).ok()?);
            }
            Keys::Encoded(kind, keys)
        };
        Some(Self(Arc::new(Members { keys, has_null })))
    }

    /// Whether a member equals `value`: `Some(true)` or `Some(false)`, or `None` when `value` is
    /// not of the members' kind (or is `NULL`), and the caller must compare it with each member.
    pub(crate) fn contains(&self, value: &ast::Value) -> Option<bool> {
        match (&self.0.keys, value) {
            (Keys::Int(keys), ast::Value::Int(i)) => Some(keys.contains(i)),
            (Keys::Encoded(kind, keys), value)
                if std::mem::discriminant(value) == *kind && !matches!(value, ast::Value::Null) =>
            {
                let key = super::index_key::encode_index_key(std::slice::from_ref(value)).ok()?;
                Some(keys.contains(&key))
            },
            _ => None,
        }
    }

    /// Whether the list has a `NULL` member.
    pub(crate) fn has_null(&self) -> bool {
        self.0.has_null
    }
}

/// Whether two values of `value`'s kind compare equal exactly when their index-key bytes are equal.
const fn held_by_contents(value: &ast::Value) -> bool {
    matches!(
        value,
        ast::Value::Bool(_)
            | ast::Value::Text(_)
            | ast::Value::Bytes(_)
            | ast::Value::Uuid(_)
            | ast::Value::Date(_)
            | ast::Value::Time(_)
            | ast::Value::Timestamp(_)
            | ast::Value::TimestampTz(_)
            | ast::Value::Macaddr(_)
            | ast::Value::Macaddr8(_)
    )
}

/// Derived from the list it sits beside, so two lists with the same members are equal whatever
/// their sets.
impl PartialEq for ConstSet {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for ConstSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConstSet")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nusadb_core::ColumnType;

    fn lit(value: ast::Value, ty: ColumnType) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::Literal(value),
            ty,
        }
    }

    fn ints(values: &[Option<i64>]) -> Vec<TypedExpr> {
        values
            .iter()
            .map(|v| lit(v.map_or(ast::Value::Null, ast::Value::Int), ColumnType::Int))
            .collect()
    }

    #[test]
    fn a_short_list_is_not_a_set() {
        assert!(ConstSet::of(&ints(&[Some(1), Some(2), Some(3)])).is_none());
    }

    #[test]
    fn integers_are_looked_up() {
        let set = ConstSet::of(&ints(&(1..=8).map(Some).collect::<Vec<_>>())).unwrap();
        assert_eq!(set.contains(&ast::Value::Int(5)), Some(true));
        assert_eq!(set.contains(&ast::Value::Int(9)), Some(false));
        assert!(!set.has_null());
        // another kind is compared member by member by the caller
        assert_eq!(set.contains(&ast::Value::Text("5".into())), None);
        assert_eq!(set.contains(&ast::Value::Null), None);
    }

    #[test]
    fn a_null_member_is_remembered() {
        let mut members: Vec<_> = (1..=7).map(Some).collect();
        members.push(None);
        let set = ConstSet::of(&ints(&members)).unwrap();
        assert!(set.has_null());
        assert_eq!(set.contains(&ast::Value::Int(7)), Some(true));
    }

    #[test]
    fn mixed_kinds_or_non_literals_are_not_a_set() {
        let mut list = ints(&(1..=8).map(Some).collect::<Vec<_>>());
        list.push(lit(ast::Value::Text("x".into()), ColumnType::Text));
        assert!(ConstSet::of(&list).is_none());
        let mut list = ints(&(1..=8).map(Some).collect::<Vec<_>>());
        list.push(TypedExpr {
            kind: TypedExprKind::Column(0),
            ty: ColumnType::Int,
        });
        assert!(ConstSet::of(&list).is_none());
        let floats: Vec<_> = (1..=8)
            .map(|i| lit(ast::Value::Float(f64::from(i)), ColumnType::Float))
            .collect();
        assert!(ConstSet::of(&floats).is_none());
    }

    #[test]
    fn text_and_bytes_are_looked_up_by_contents() {
        let text: Vec<_> = ["a", "", "b", "ab", "a\0", "c", "d", "e"]
            .iter()
            .map(|s| lit(ast::Value::Text((*s).into()), ColumnType::Text))
            .collect();
        let set = ConstSet::of(&text).unwrap();
        assert_eq!(set.contains(&ast::Value::Text("a\0".into())), Some(true));
        assert_eq!(set.contains(&ast::Value::Text(String::new())), Some(true));
        assert_eq!(set.contains(&ast::Value::Text("a\0\0".into())), Some(false));
        let bytes: Vec<_> = (0u8..8)
            .map(|i| {
                lit(
                    ast::Value::Bytes(vec![0; usize::from(i)]),
                    ColumnType::Bytes,
                )
            })
            .collect();
        let set = ConstSet::of(&bytes).unwrap();
        assert_eq!(set.contains(&ast::Value::Bytes(vec![0, 0, 0])), Some(true));
        assert_eq!(set.contains(&ast::Value::Bytes(vec![0; 8])), Some(false));
        assert_eq!(set.contains(&ast::Value::Bytes(vec![1])), Some(false));
    }
}
