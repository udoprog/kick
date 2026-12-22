use std::borrow::Cow;

use crate::rstr::RStr;

use super::Node;
use super::eval::Expr;

/// What is looked up in a value.
pub(super) enum Key<'m> {
    /// Everything in it.
    Star,
    /// What has a name, or a position in a list.
    Value(Expr<'m>),
}

impl<'m> Key<'m> {
    /// What the key is called when telling what an expression reads.
    pub(super) fn to_name(&self) -> Cow<'m, str> {
        match self {
            Self::Star => Cow::Borrowed("*"),
            Self::Value(Expr::String(Cow::Borrowed(name))) => name.to_string_lossy(),
            Self::Value(value) => Cow::Owned(value.to_text().to_string()),
        }
    }
}

/// Somewhere among the values which expressions read, so that only what an
/// expression ends up with is copied.
pub(super) enum Place<'m> {
    Node(&'m Node),
    Value(Expr<'m>),
    /// What a `*` gives, where keys apply to each item.
    Filter(Vec<Place<'m>>),
}

impl<'m> Place<'m> {
    pub(super) fn index(self, key: &Key<'_>) -> Self {
        match (self, key) {
            (Self::Filter(places), Key::Star) => {
                Self::Filter(places.into_iter().flat_map(Self::values).collect())
            }
            (Self::Filter(places), Key::Value(key)) => {
                Self::Filter(places.into_iter().filter_map(|p| p.get(key)).collect())
            }
            (place, Key::Star) => Self::Filter(place.values()),
            (place, Key::Value(key)) => place.get(key).unwrap_or(Self::Value(Expr::Null)),
        }
    }

    fn get(self, key: &Expr<'_>) -> Option<Self> {
        match self {
            Self::Node(node) => {
                if let Some(items) = &node.items {
                    return items.get(position(key)?).map(Self::Node);
                }

                let name = key.is_primitive().then(|| key.to_text())?;
                let child = node.children.get(name.to_exposed().as_ref());
                child.map(Self::Node)
            }
            Self::Value(Expr::Array(values)) => {
                let value = values.into_iter().nth(position(key)?);
                value.map(Self::Value)
            }
            Self::Value(Expr::Object(values)) => {
                let key = key.is_primitive().then(|| key.to_text())?;
                let mut values = values.into_iter();
                let (_, value) = values.find(|(name, _)| name.exposed_eq(&key))?;
                Some(Self::Value(value))
            }
            Self::Value(..) | Self::Filter(..) => None,
        }
    }

    fn values(self) -> Vec<Self> {
        match self {
            Self::Node(node) => match &node.items {
                Some(items) => items.iter().map(Self::Node).collect(),
                None => node.children.values().map(Self::Node).collect(),
            },
            Self::Value(Expr::Array(values)) => values.into_iter().map(Self::Value).collect(),
            Self::Value(Expr::Object(values)) => {
                let values = values.into_iter();
                values.map(|(_, value)| Self::Value(value)).collect()
            }
            Self::Value(..) => Vec::new(),
            Self::Filter(places) => places,
        }
    }

    /// Test if there is nothing here.
    pub(super) fn is_nothing(&self) -> bool {
        match self {
            Self::Node(..) => false,
            Self::Value(value) => matches!(value, Expr::Null),
            Self::Filter(places) => places.is_empty(),
        }
    }

    pub(super) fn into_expr(self) -> Expr<'m> {
        match self {
            Self::Node(node) => node_to_expr(node),
            Self::Value(value) => value,
            Self::Filter(places) => Expr::Array(places.into_iter().map(Self::into_expr).collect()),
        }
    }
}

fn node_to_expr(node: &Node) -> Expr<'_> {
    if let Some(value) = &node.value {
        return Expr::String(Cow::Borrowed(value));
    }

    if let Some(items) = &node.items {
        return Expr::Array(items.iter().map(node_to_expr).collect());
    }

    let children = node.children.iter();
    let children = children.map(|(k, v)| (Cow::Borrowed(RStr::new(k)), node_to_expr(v)));
    Expr::Object(children.collect())
}

/// Get the position in a list which a key stands for.
fn position(key: &Expr<'_>) -> Option<usize> {
    let position = key.as_f64();
    let is_position = position >= 0.0 && position <= f64::from(i32::MAX);
    is_position.then_some(position as usize)
}
