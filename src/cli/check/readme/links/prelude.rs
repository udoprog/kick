//! A static table of items from the standard library which item links in the
//! README may name without a local definition: the types, traits and
//! functions of the prelude, primitive types, and a selection of commonly
//! linked items by their full `std::`, `core::` or `alloc::` path.
//!
//! Only consulted once a link fails to resolve to an item of the crate, so
//! local items shadow these.

use super::Kind;

const DOCS: &str = "https://doc.rust-lang.org";

/// Which of the standard library crates have an item at its path.
const CORE: u8 = 0b001;
const ALLOC: u8 = 0b010;
const STD: u8 = 0b100;
const ALL: u8 = CORE | ALLOC | STD;
const CORE_STD: u8 = CORE | STD;
const ALLOC_STD: u8 = ALLOC | STD;

struct Entry {
    /// The path of the module the item is documented in, from the crate
    /// root.
    module: &'static [&'static str],
    /// The enum a variant belongs to.
    parent: Option<&'static str>,
    name: &'static str,
    kind: Kind,
    /// Whether the item is in the prelude, and can be named without a path.
    prelude: bool,
    crates: u8,
}

macro_rules! entries {
    ($($prelude:ident $crates:ident $kind:ident [$($module:literal),*] $(:: $parent:literal)? $name:literal;)*) => {
        &[$(Entry {
            module: &[$($module),*],
            parent: entries!(@parent $($parent)?),
            name: $name,
            kind: Kind::$kind,
            prelude: entries!(@prelude $prelude),
            crates: $crates,
        }),*]
    };

    (@parent) => { None };
    (@parent $parent:literal) => { Some($parent) };
    (@prelude prelude) => { true };
    (@prelude path) => { false };
}

const ENTRIES: &[Entry] = entries! {
    prelude CORE_STD Enum ["option"] "Option";
    prelude CORE_STD Variant ["option"] :: "Option" "Some";
    prelude CORE_STD Variant ["option"] :: "Option" "None";
    prelude CORE_STD Enum ["result"] "Result";
    prelude CORE_STD Variant ["result"] :: "Result" "Ok";
    prelude CORE_STD Variant ["result"] :: "Result" "Err";
    prelude ALLOC_STD Struct ["string"] "String";
    prelude ALLOC_STD Trait ["string"] "ToString";
    prelude ALLOC_STD Struct ["vec"] "Vec";
    prelude ALLOC_STD Struct ["boxed"] "Box";
    prelude ALLOC_STD Trait ["borrow"] "ToOwned";
    prelude CORE_STD Trait ["clone"] "Clone";
    prelude CORE_STD Trait ["marker"] "Copy";
    prelude CORE_STD Trait ["marker"] "Send";
    prelude CORE_STD Trait ["marker"] "Sized";
    prelude CORE_STD Trait ["marker"] "Sync";
    prelude CORE_STD Trait ["marker"] "Unpin";
    prelude CORE_STD Trait ["ops"] "Drop";
    prelude CORE_STD Trait ["ops"] "Fn";
    prelude CORE_STD Trait ["ops"] "FnMut";
    prelude CORE_STD Trait ["ops"] "FnOnce";
    prelude CORE_STD Fn ["mem"] "drop";
    prelude CORE_STD Trait ["iter"] "Iterator";
    prelude CORE_STD Trait ["iter"] "IntoIterator";
    prelude CORE_STD Trait ["iter"] "DoubleEndedIterator";
    prelude CORE_STD Trait ["iter"] "ExactSizeIterator";
    prelude CORE_STD Trait ["iter"] "Extend";
    prelude CORE_STD Trait ["iter"] "FromIterator";
    prelude CORE_STD Trait ["default"] "Default";
    prelude CORE_STD Trait ["cmp"] "Eq";
    prelude CORE_STD Trait ["cmp"] "PartialEq";
    prelude CORE_STD Trait ["cmp"] "Ord";
    prelude CORE_STD Trait ["cmp"] "PartialOrd";
    prelude CORE_STD Trait ["convert"] "AsRef";
    prelude CORE_STD Trait ["convert"] "AsMut";
    prelude CORE_STD Trait ["convert"] "From";
    prelude CORE_STD Trait ["convert"] "Into";
    prelude CORE_STD Trait ["convert"] "TryFrom";
    prelude CORE_STD Trait ["convert"] "TryInto";
    path ALLOC_STD Enum ["borrow"] "Cow";
    path CORE_STD Trait ["borrow"] "Borrow";
    path CORE_STD Trait ["borrow"] "BorrowMut";
    path ALLOC_STD Struct ["collections"] "BTreeMap";
    path ALLOC_STD Struct ["collections"] "BTreeSet";
    path ALLOC_STD Struct ["collections"] "BinaryHeap";
    path ALLOC_STD Struct ["collections"] "LinkedList";
    path ALLOC_STD Struct ["collections"] "VecDeque";
    path STD Struct ["collections"] "HashMap";
    path STD Struct ["collections"] "HashSet";
    path ALLOC_STD Struct ["rc"] "Rc";
    path ALLOC_STD Struct ["sync"] "Arc";
    path STD Struct ["sync"] "Mutex";
    path STD Struct ["sync"] "RwLock";
    path CORE_STD Struct ["cell"] "Cell";
    path CORE_STD Struct ["cell"] "RefCell";
    path ALL Trait ["fmt"] "Debug";
    path ALL Trait ["fmt"] "Display";
    path ALL Trait ["fmt"] "Write";
    path ALL Struct ["fmt"] "Formatter";
    path ALL Struct ["fmt"] "Error";
    path CORE_STD Trait ["error"] "Error";
    path CORE_STD Trait ["hash"] "Hash";
    path CORE_STD Trait ["hash"] "Hasher";
    path CORE_STD Trait ["future"] "Future";
    path CORE_STD Trait ["future"] "IntoFuture";
    path CORE_STD Struct ["pin"] "Pin";
    path CORE_STD Struct ["marker"] "PhantomData";
    path CORE_STD Trait ["ops"] "Deref";
    path CORE_STD Trait ["ops"] "DerefMut";
    path CORE_STD Trait ["str"] "FromStr";
    path CORE_STD Struct ["time"] "Duration";
    path STD Struct ["time"] "Instant";
    path STD Struct ["time"] "SystemTime";
    path STD Trait ["io"] "Read";
    path STD Trait ["io"] "Write";
    path STD Trait ["io"] "BufRead";
    path STD Struct ["io"] "Error";
    path STD Enum ["io"] "ErrorKind";
    path STD Struct ["path"] "Path";
    path STD Struct ["path"] "PathBuf";
    path STD Struct ["ffi"] "OsStr";
    path STD Struct ["ffi"] "OsString";
    path CORE_STD Struct ["ffi"] "CStr";
    path ALLOC_STD Struct ["ffi"] "CString";
    path STD Struct ["net"] "SocketAddr";
    path STD Struct ["fs"] "File";
};

/// Primitive types which links may name without a disambiguator.
const PRIMITIVES: &[&str] = &[
    "bool", "char", "str", "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64",
    "u128", "usize", "f32", "f64",
];

/// Primitive types which have a page, but which need `prim@` to be linked
/// to by name.
const PRIM_ONLY: &[&str] = &[
    "array",
    "slice",
    "tuple",
    "unit",
    "reference",
    "pointer",
    "fn",
    "never",
];

/// Test if `name` is a primitive type which can be linked to by name alone.
pub(super) fn is_primitive(name: &str) -> bool {
    PRIMITIVES.contains(&name)
}

/// The URL of the documentation of the standard library item at `path`, if
/// it is in the table and of a kind `allows` accepts. `prim` is whether the
/// link asks for a primitive type with `prim@`, which is needed to name the
/// primitive types without a name of their own, such as `slice`.
pub(super) fn resolve(path: &[&str], prim: bool, allows: impl Fn(Kind) -> bool) -> Option<String> {
    let (krate, flag, rest) = match path {
        [krate @ ("std" | "core" | "alloc"), rest @ ..] => {
            let flag = match *krate {
                "core" => CORE,
                "alloc" => ALLOC,
                _ => STD,
            };

            (*krate, flag, rest)
        }
        _ => ("std", STD, path),
    };

    let prelude = rest.len() == path.len();

    if let [name] = rest
        && (PRIMITIVES.contains(name) || prim && PRIM_ONLY.contains(name))
        && allows(Kind::Primitive)
    {
        return Some(format!("{DOCS}/{krate}/primitive.{name}.html"));
    }

    let entry = ENTRIES.iter().find(|e| {
        e.crates & flag != 0
            && allows(e.kind)
            && if prelude {
                e.prelude && rest == [e.name]
            } else {
                entry_path(e).eq(rest.iter().copied())
            }
    })?;

    let mut url = format!("{DOCS}/{krate}/");

    for module in entry.module {
        url.push_str(module);
        url.push('/');
    }

    match entry.parent {
        Some(parent) => url.push_str(&format!("enum.{parent}.html#variant.{}", entry.name)),
        None => url.push_str(&entry.kind.page(entry.name)?),
    }

    Some(url)
}

fn entry_path(e: &Entry) -> impl Iterator<Item = &'static str> {
    e.module
        .iter()
        .copied()
        .chain(e.parent)
        .chain(std::iter::once(e.name))
}
