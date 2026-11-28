//! Rewriting of rustdoc intra-doc links into absolute docs.rs links for the
//! generated README.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::rc::Rc;

use anyhow::Result;
use pulldown_cmark::{BrokenLink, CowStr, Event, LinkType, Options, Parser, Tag};
use relative_path::{RelativePath, RelativePathBuf};
use reqwest::Url;

use super::items::{self, File, Member, ProcMacro, Syntax};

/// Upper bound on the number of module files visited when looking for
/// exported macros.
const MAX_MODULES: usize = 1024;

/// Upper bound on the number of re-exports followed to find an item.
const MAX_REEXPORTS: usize = 16;

const UNSUPPORTED: &str = "glob re-exports, re-exports from external crates and items defined by macros are not supported";

/// Access to the crate sources.
pub(super) trait Sources {
    fn read(&self, path: &RelativePath) -> Result<Option<String>>;
}

/// Where the crate documentation lives on docs.rs.
pub(super) struct DocsRs<'a> {
    pub(super) package: Option<&'a str>,
    /// The identifier of the library crate, `None` if the package has no
    /// library target.
    pub(super) crate_ident: Option<String>,
    pub(super) entry: &'a RelativePath,
}

/// A link which could not be rewritten.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LinkError {
    pub(super) offset: usize,
    pub(super) link: String,
    pub(super) reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Struct,
    Enum,
    Trait,
    Union,
    Mod,
    Const,
    Fn,
    Type,
    Static,
    Macro,
    Derive,
    Attr,
    Field,
    Variant,
    Method,
}

impl Kind {
    fn page(self, name: &str) -> Option<String> {
        let prefix = match self {
            Kind::Struct => "struct",
            Kind::Enum => "enum",
            Kind::Trait => "trait",
            Kind::Union => "union",
            Kind::Const => "constant",
            Kind::Fn => "fn",
            Kind::Type => "type",
            Kind::Static => "static",
            Kind::Macro => "macro",
            Kind::Derive => "derive",
            Kind::Attr => "attr",
            Kind::Mod => return Some(format!("{name}/index.html")),
            Kind::Field | Kind::Variant | Kind::Method => return None,
        };

        Some(format!("{prefix}.{name}.html"))
    }

    fn is_type(self) -> bool {
        matches!(self, Kind::Struct | Kind::Enum | Kind::Union | Kind::Trait)
    }
}

const TYPE_NS: &[Kind] = &[
    Kind::Struct,
    Kind::Enum,
    Kind::Trait,
    Kind::Union,
    Kind::Type,
    Kind::Mod,
];
const VALUE_NS: &[Kind] = &[Kind::Fn, Kind::Const, Kind::Static];
const MACRO_NS: &[Kind] = &[Kind::Macro, Kind::Derive, Kind::Attr];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    Any,
    Kinds(&'static [Kind]),
    Unsupported,
}

impl Filter {
    fn from_disambiguator(d: &str) -> Option<Self> {
        let kinds: &'static [Kind] = match d {
            "struct" => &[Kind::Struct],
            "enum" => &[Kind::Enum],
            "trait" => &[Kind::Trait],
            "union" => &[Kind::Union],
            "mod" | "module" => &[Kind::Mod],
            "const" | "constant" => &[Kind::Const],
            "fn" | "function" | "method" => &[Kind::Fn, Kind::Method],
            "tyalias" => &[Kind::Type],
            "static" => &[Kind::Static],
            "macro" => MACRO_NS,
            "derive" => &[Kind::Derive],
            "attr" => &[Kind::Attr],
            "field" => &[Kind::Field],
            "variant" => &[Kind::Variant],
            "type" => TYPE_NS,
            "value" => VALUE_NS,
            "prim" | "primitive" => return Some(Filter::Unsupported),
            _ => return None,
        };

        Some(Filter::Kinds(kinds))
    }

    fn allows(self, kind: Kind) -> bool {
        match self {
            Filter::Any => true,
            Filter::Kinds(kinds) => kinds.contains(&kind),
            Filter::Unsupported => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Suffix {
    None,
    Bang,
    Parens,
}

/// A link destination which looks like a rustdoc item path.
#[derive(Debug)]
struct ItemLink<'a> {
    filter: Filter,
    path: Vec<&'a str>,
    suffix: Suffix,
    /// The `#fragment` to add to the URL of the item.
    fragment: Option<&'a str>,
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();

    let Some(first) = chars.next() else {
        return false;
    };

    (first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
        && s != "_"
}

impl<'a> ItemLink<'a> {
    fn parse(s: &'a str) -> Option<Self> {
        let s = s.trim();

        let s = s
            .strip_prefix('`')
            .and_then(|s| s.strip_suffix('`'))
            .unwrap_or(s);

        let (s, fragment) = match s.split_once('#') {
            Some((s, fragment))
                if !fragment.is_empty()
                    && !fragment.contains(|c: char| c == '#' || c.is_whitespace()) =>
            {
                (s, Some(fragment))
            }
            Some(..) => return None,
            None => (s, None),
        };

        let (filter, s) = match s.split_once('@') {
            Some((d, rest)) => (Filter::from_disambiguator(d)?, rest),
            None => (Filter::Any, s),
        };

        let (s, suffix) = if let Some(s) = s.strip_suffix('!') {
            (s, Suffix::Bang)
        } else if let Some(s) = s.strip_suffix("()") {
            (s, Suffix::Parens)
        } else {
            (s, Suffix::None)
        };

        let (path, _) = split_path(s)?;

        Some(Self {
            filter,
            path,
            suffix,
            fragment,
        })
    }
}

/// Split an item path into its segments, leaving out generic parameters the
/// way rustdoc does, so that `Vec::<T>::new` and `Ref<[T]>` link to
/// `Vec::new` and `Ref`. Returns whether there were generic parameters.
fn split_path(s: &str) -> Option<(Vec<&str>, bool)> {
    fn push<'a>(segments: &mut Vec<&'a str>, segment: &'a str, generics: bool) -> Option<()> {
        // The `<T>` of a turbofish such as `Vec::<T>::new`.
        if segment.is_empty() && generics && !segments.is_empty() {
            return Some(());
        }

        if !is_ident(segment) {
            return None;
        }

        segments.push(segment);
        Some(())
    }

    let mut segments = Vec::new();
    let mut any_generics = false;
    let mut depth = 0usize;
    let mut start = 0;
    // Where generic parameters start in the current segment.
    let mut generics = None;
    let mut prev = None;
    let mut chars = s.char_indices().peekable();

    while let Some((index, c)) = chars.next() {
        match c {
            '<' => {
                if depth == 0 {
                    if generics.is_some() {
                        return None;
                    }

                    generics = Some(index);
                    any_generics = true;
                }

                depth = depth.checked_add(1)?;
            }
            // The `>` of a `->` in `Fn() -> T` does not close anything.
            '>' if prev != Some('-') => {
                depth = depth.checked_sub(1)?;
            }
            ':' if depth == 0 && chars.peek().map(|&(_, c)| c) == Some(':') => {
                chars.next();
                let segment = s.get(start..generics.unwrap_or(index))?;
                push(&mut segments, segment, generics.is_some())?;
                start = index.checked_add(2)?;
                generics = None;
                prev = None;
                continue;
            }
            // Nothing may follow the generic parameters of a segment.
            _ if depth == 0 && generics.is_some() => return None,
            _ => {}
        }

        prev = Some(c);
    }

    if depth != 0 {
        return None;
    }

    let segment = s.get(start..generics.unwrap_or(s.len()))?;
    push(&mut segments, segment, generics.is_some())?;
    Some((segments, any_generics))
}

/// Test if the given link destination is an intra-doc link.
pub(super) fn is_item_link(dest: &str) -> bool {
    ItemLink::parse(dest).is_some()
}

enum Unresolved {
    NotFound(String),
    Other(String),
}

impl Unresolved {
    fn into_reason(self) -> String {
        match self {
            Unresolved::NotFound(reason) | Unresolved::Other(reason) => reason,
        }
    }
}

fn other(reason: impl Into<String>) -> Unresolved {
    Unresolved::Other(reason.into())
}

fn item_kind(syntax: Syntax) -> Option<Kind> {
    Some(match syntax {
        Syntax::Fn => Kind::Fn,
        Syntax::Struct => Kind::Struct,
        Syntax::Enum => Kind::Enum,
        Syntax::Union => Kind::Union,
        Syntax::Trait => Kind::Trait,
        Syntax::TypeAlias => Kind::Type,
        Syntax::Const => Kind::Const,
        Syntax::Static => Kind::Static,
        Syntax::Mod => Kind::Mod,
        _ => return None,
    })
}

/// A module, which is a file and a path of inline modules inside of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Module {
    path: RelativePathBuf,
    /// Whether child modules are found next to this file, as for `lib.rs`
    /// and `mod.rs`.
    is_root: bool,
    inline: Vec<String>,
}

impl Module {
    /// The directory of child module files.
    fn child_dir(&self) -> Option<RelativePathBuf> {
        let parent = self.path.parent()?;

        let mut dir = if self.is_root {
            parent.to_owned()
        } else {
            parent.join(self.path.file_stem()?)
        };

        for name in &self.inline {
            dir.push(name);
        }

        Some(dir)
    }

    /// The directory `#[path]` attributes are relative to.
    fn path_dir(&self) -> Option<RelativePathBuf> {
        if self.inline.is_empty() {
            Some(self.path.parent()?.to_owned())
        } else {
            self.child_dir()
        }
    }

    fn inline(&self, name: &str) -> Self {
        let mut inline = self.inline.clone();
        inline.push(name.to_owned());

        Self {
            path: self.path.clone(),
            is_root: self.is_root,
            inline,
        }
    }
}

impl fmt::Display for Module {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}`", self.path)?;

        if !self.inline.is_empty() {
            write!(f, " (inline module `{}`)", self.inline.join("::"))?;
        }

        Ok(())
    }
}

/// A module in which items are looked up.
#[derive(Clone)]
struct Place {
    module: Module,
    /// The directory of the module documentation relative to the crate root.
    url: String,
    /// Whether the module is reachable through public modules.
    public: bool,
}

/// An item found in a module.
#[derive(Clone)]
struct Found {
    kind: Kind,
    /// The directory of the documentation page of the item.
    url: String,
    /// The name of the documentation page of the item.
    name: String,
    /// Whether the item is reachable through public items.
    public: bool,
    /// The module the item is defined in, and its name there.
    def: Module,
    def_name: String,
    /// For modules, where their items are.
    target: Option<Result<Module, String>>,
}

impl Found {
    fn enter(&self) -> Result<Place, Unresolved> {
        let module = match &self.target {
            Some(Ok(module)) => module.clone(),
            Some(Err(reason)) => return Err(other(reason.clone())),
            None => return Err(other(format!("`{}` is not a module", self.name))),
        };

        Ok(Place {
            module,
            url: format!("{}{}/", self.url, self.name),
            public: self.public,
        })
    }
}

struct Resolver<'a> {
    docs: &'a DocsRs<'a>,
    sources: &'a dyn Sources,
    cache: HashMap<RelativePathBuf, Option<Rc<File>>>,
}

impl Resolver<'_> {
    fn file(&mut self, path: &RelativePath) -> Result<Option<Rc<File>>, Unresolved> {
        if let Some(file) = self.cache.get(path) {
            return Ok(file.clone());
        }

        let file = match self
            .sources
            .read(path)
            .map_err(|e| other(format!("{path}: {e}")))?
        {
            Some(source) => Some(Rc::new(
                items::parse(source).map_err(|e| other(format!("{path}: {e}")))?,
            )),
            None => None,
        };

        self.cache.insert(path.to_owned(), file.clone());
        Ok(file)
    }

    fn module_file(&mut self, module: &Module) -> Result<Rc<File>, Unresolved> {
        self.file(&module.path)?
            .ok_or_else(|| other(format!("cannot read the module source `{}`", module.path)))
    }

    fn root(&self) -> Module {
        Module {
            path: self.docs.entry.to_owned(),
            is_root: true,
            inline: Vec::new(),
        }
    }

    fn root_place(&self) -> Place {
        Place {
            module: self.root(),
            url: String::new(),
            public: true,
        }
    }

    fn child(
        &mut self,
        module: &Module,
        name: &str,
        path: Option<&str>,
    ) -> Result<Module, Unresolved> {
        if let Some(path) = path {
            let file = module
                .path_dir()
                .ok_or_else(|| other(format!("cannot find the directory of {module}")))?
                .join_normalized(path);

            if self.file(&file)?.is_none() {
                return Err(other(format!(
                    "cannot find the source of module `{name}` at `{file}`"
                )));
            }

            return Ok(Module {
                path: file,
                is_root: true,
                inline: Vec::new(),
            });
        }

        let dir = module
            .child_dir()
            .ok_or_else(|| other(format!("cannot find the directory of {module}")))?;

        for (file, is_root) in [
            (dir.join(format!("{name}.rs")), false),
            (dir.join(name).join("mod.rs"), true),
        ] {
            if self.file(&file)?.is_some() {
                return Ok(Module {
                    path: file,
                    is_root,
                    inline: Vec::new(),
                });
            }
        }

        Err(other(format!("cannot find the source of module `{name}`")))
    }

    /// Find the items named `name` in a module, of any visibility, including
    /// those re-exported with a simple `pub use`.
    fn find(&mut self, place: &Place, name: &str, depth: usize) -> Result<Vec<Found>, Unresolved> {
        let file = self.module_file(&place.module)?;

        let scope = file
            .scope(&place.module.inline)
            .ok_or_else(|| other(format!("cannot find {}", place.module)))?;

        let mut found = Vec::new();
        let mut reexports = Vec::new();

        for item in scope.items() {
            if item.kind() == Syntax::Use {
                if item.is_public() {
                    for tree in item.use_trees() {
                        if tree.name() == Some(name) {
                            reexports.push(
                                tree.path
                                    .iter()
                                    .map(|s| (*s).to_owned())
                                    .collect::<Vec<_>>(),
                            );
                        }
                    }
                }

                continue;
            }

            // Procedural macros live in the macro namespace, under the name
            // they are used by, rather than as functions.
            if item.kind() == Syntax::Fn
                && let Some(proc_macro) = item.proc_macro()
            {
                let (kind, macro_name) = match proc_macro {
                    ProcMacro::Derive(derive) => (Kind::Derive, Some(derive)),
                    ProcMacro::Attr => (Kind::Attr, item.name()),
                    ProcMacro::Bang => (Kind::Macro, item.name()),
                };

                if macro_name == Some(name) {
                    found.push(Found {
                        kind,
                        url: place.url.clone(),
                        name: name.to_owned(),
                        public: place.public && item.is_public(),
                        def: place.module.clone(),
                        def_name: name.to_owned(),
                        target: None,
                    });
                }

                continue;
            }

            if item.name() != Some(name) {
                continue;
            }

            let Some(kind) = item_kind(item.kind()) else {
                continue;
            };

            let target = if kind == Kind::Mod {
                Some(match item.block() {
                    Some(..) => Ok(place.module.inline(name)),
                    None => self
                        .child(&place.module, name, item.path_attribute())
                        .map_err(Unresolved::into_reason),
                })
            } else {
                None
            };

            found.push(Found {
                kind,
                url: place.url.clone(),
                name: name.to_owned(),
                public: place.public && item.is_public(),
                def: place.module.clone(),
                def_name: name.to_owned(),
                target,
            });
        }

        for path in reexports {
            found.extend(self.reexport(place, name, &path, depth)?);
        }

        Ok(found)
    }

    /// Follow a `pub use self::..`, `pub use crate::..` or `pub use m::..`
    /// re-export, where `m` is a module declared in the same module.
    fn reexport(
        &mut self,
        place: &Place,
        name: &str,
        path: &[String],
        depth: usize,
    ) -> Result<Vec<Found>, Unresolved> {
        let depth = depth.saturating_add(1);

        if depth > MAX_REEXPORTS {
            return Err(other(format!(
                "too many nested re-exports when looking for `{name}`"
            )));
        }

        let (mut current, rest) = match path.split_first() {
            Some((first, rest)) if first == "crate" => (self.root_place(), rest),
            Some((first, rest)) if first == "self" => (place.clone(), rest),
            Some((first, _)) if self.declares_mod(place, first)? => (place.clone(), path),
            _ => return Ok(Vec::new()),
        };

        let Some((last, modules)) = rest.split_last() else {
            return Ok(Vec::new());
        };

        for segment in modules {
            let found = self.find(&current, segment, depth)?;

            let Some(module) = found.iter().find(|f| f.kind == Kind::Mod) else {
                return Ok(Vec::new());
            };

            current = module.enter()?;
        }

        let targets = self.find(&current, last, depth)?;

        // Items which are not reachable where they are defined are documented
        // where they are re-exported.
        Ok(targets
            .into_iter()
            .map(|target| {
                if target.public {
                    return target;
                }

                Found {
                    url: place.url.clone(),
                    name: name.to_owned(),
                    public: place.public,
                    ..target
                }
            })
            .collect())
    }

    /// Whether a module named `name` is declared (not re-exported) in the
    /// module at `place`.
    fn declares_mod(&mut self, place: &Place, name: &str) -> Result<bool, Unresolved> {
        let file = self.module_file(&place.module)?;

        let scope = file
            .scope(&place.module.inline)
            .ok_or_else(|| other(format!("cannot find {}", place.module)))?;

        Ok(scope
            .items()
            .any(|item| item.kind() == Syntax::Mod && item.name() == Some(name)))
    }

    fn find_public(&mut self, place: &Place, name: &str) -> Result<Vec<Found>, Unresolved> {
        let mut found = self.find(place, name, 0)?;
        found.retain(|f| f.public);
        Ok(found)
    }

    fn find_macro(&mut self, name: &str) -> Result<bool, Unresolved> {
        let mut queue = vec![self.root()];
        let mut seen = HashSet::new();

        while let Some(module) = queue.pop() {
            if seen.len() >= MAX_MODULES || !seen.insert(module.path.clone()) {
                continue;
            }

            let Some(file) = self.file(&module.path)? else {
                continue;
            };

            let Some(root) = file.scope::<String>(&[]) else {
                continue;
            };

            let mut scopes = vec![(root, module)];

            while let Some((scope, module)) = scopes.pop() {
                for item in scope.items() {
                    match item.kind() {
                        Syntax::MacroRules
                            if item.name() == Some(name) && item.is_macro_export() =>
                        {
                            return Ok(true);
                        }
                        Syntax::Mod => {
                            let Some(child) = item.name() else {
                                continue;
                            };

                            if let Some(block) = item.block() {
                                scopes.push((block, module.inline(child)));
                            } else if let Ok(child) =
                                self.child(&module, child, item.path_attribute())
                            {
                                queue.push(child);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        Ok(false)
    }

    fn base(&self) -> Result<String, Unresolved> {
        let crate_ident = self.docs.crate_ident.as_deref().ok_or_else(|| {
            other("the package has no library target, so docs.rs has no item documentation to link to")
        })?;

        let package = self
            .docs
            .package
            .ok_or_else(|| other("the README does not belong to a package"))?;

        Ok(format!("https://docs.rs/{package}/latest/{crate_ident}/"))
    }

    fn resolve(&mut self, link: &ItemLink<'_>) -> Result<String, Unresolved> {
        let base = self.base()?;
        let path = self.resolve_path(link)?;
        let Some(fragment) = link.fragment else {
            return Ok(format!("{base}{path}"));
        };

        if path.contains('#') {
            return Err(other(
                "a link to a member already points into the page of its parent and cannot have an anchor",
            ));
        }

        Ok(format!("{base}{path}#{fragment}"))
    }

    /// Resolve the path of the item's page relative to the crate root.
    fn resolve_path(&mut self, link: &ItemLink<'_>) -> Result<String, Unresolved> {
        if link.filter == Filter::Unsupported {
            return Err(other("this kind of item is not supported"));
        }

        let mut path = link.path.as_slice();

        if let Some((first, rest)) = path.split_first()
            && matches!(*first, "crate" | "self")
        {
            path = rest;
        }

        if path
            .iter()
            .any(|segment| matches!(*segment, "crate" | "self" | "super" | "Self"))
        {
            return Err(other("relative paths are not supported"));
        }

        let Some((name, modules)) = path.split_last() else {
            return Ok("index.html".to_owned());
        };

        if link.suffix == Suffix::Bang || link.filter == Filter::Kinds(MACRO_NS) {
            return self.resolve_macro(link, modules, name);
        }

        let mut place = self.root_place();

        for (index, segment) in modules.iter().enumerate() {
            let found = self.find_public(&place, segment)?;

            if let Some(module) = found.iter().find(|f| f.kind == Kind::Mod) {
                place = module.enter()?;
                continue;
            }

            if index.checked_add(1) == Some(modules.len())
                && let Some(parent) = found.iter().find(|f| f.kind.is_type())
            {
                let page = parent
                    .kind
                    .page(&parent.name)
                    .ok_or_else(|| other("unsupported parent item"))?;
                let anchor = self.member(parent, name, link)?;
                return Ok(format!("{}{page}#{anchor}", parent.url));
            }

            return Err(Unresolved::NotFound(format!(
                "no public module or type `{segment}` declared in {} ({UNSUPPORTED})",
                place.module
            )));
        }

        let mut candidates = Vec::<Found>::new();

        for found in self.find_public(&place, name)? {
            if !link.filter.allows(found.kind)
                || (link.suffix == Suffix::Parens && found.kind != Kind::Fn)
            {
                continue;
            }

            if !candidates
                .iter()
                .any(|c| c.kind == found.kind && c.url == found.url && c.name == found.name)
            {
                candidates.push(found);
            }
        }

        let found = match candidates.as_slice() {
            [found] => found,
            [] => {
                return Err(Unresolved::NotFound(format!(
                    "no matching public item `{name}` declared in {} ({UNSUPPORTED})",
                    place.module
                )));
            }
            _ => {
                return Err(other(format!(
                    "`{name}` is ambiguous, add a disambiguator such as `struct@` or `fn@`"
                )));
            }
        };

        let page = found
            .kind
            .page(&found.name)
            .ok_or_else(|| other("unsupported item kind"))?;
        Ok(format!("{}{page}", found.url))
    }

    /// Resolve a link in the macro namespace, `name!` or `macro@name`, which
    /// is either a `#[macro_export]` macro or a procedural macro.
    fn resolve_macro(
        &mut self,
        link: &ItemLink<'_>,
        modules: &[&str],
        name: &str,
    ) -> Result<String, Unresolved> {
        if !modules.is_empty() {
            return Err(other("exported macros live at the crate root"));
        }

        // `name!` only names function-like macros.
        let kinds = if link.suffix == Suffix::Bang {
            &[Kind::Macro][..]
        } else {
            MACRO_NS
        };

        let mut pages = Vec::new();

        if self.find_macro(name)? {
            pages.push(format!("macro.{name}.html"));
        }

        for found in self.find_public(&self.root_place(), name)? {
            if !kinds.contains(&found.kind) {
                continue;
            }

            if let Some(page) = found.kind.page(&found.name) {
                let page = format!("{}{page}", found.url);

                if !pages.contains(&page) {
                    pages.push(page);
                }
            }
        }

        let mut pages = pages.into_iter();

        match (pages.next(), pages.next()) {
            (Some(page), None) => Ok(page),
            (None, _) => Err(Unresolved::NotFound(format!(
                "no `#[macro_export]` or procedural macro named `{name}` found"
            ))),
            (Some(_), Some(_)) => Err(other(format!(
                "`{name}` is ambiguous, add a disambiguator such as `derive@` or `attr@`"
            ))),
        }
    }

    fn member(
        &mut self,
        parent: &Found,
        name: &str,
        link: &ItemLink<'_>,
    ) -> Result<String, Unresolved> {
        if parent.kind == Kind::Trait {
            return self.trait_member(parent, name, link);
        }

        let kind = match link.filter {
            Filter::Kinds(&[Kind::Field]) => Kind::Field,
            Filter::Kinds(&[Kind::Variant]) => Kind::Variant,
            Filter::Kinds(&[Kind::Const]) => Kind::Const,
            Filter::Kinds(&[Kind::Fn, Kind::Method]) => Kind::Method,
            Filter::Any if link.suffix == Suffix::Parens => Kind::Method,
            Filter::Any => {
                let file = self.module_file(&parent.def)?;

                let members = file
                    .scope(&parent.def.inline)
                    .map(|scope| scope.members(&parent.def_name, name))
                    .unwrap_or_default();

                match members.as_slice() {
                    [Member::Method] => Kind::Method,
                    [Member::Const] => Kind::Const,
                    [Member::Type] => Kind::Type,
                    [Member::Variant] => Kind::Variant,
                    [Member::Field] => Kind::Field,
                    [] => {
                        return Err(other(format!(
                            "cannot tell what kind of member `{name}` is, add a disambiguator such as `method@` or `field@`"
                        )));
                    }
                    _ => {
                        return Err(other(format!(
                            "`{name}` is ambiguous, add a disambiguator such as `method@` or `field@`"
                        )));
                    }
                }
            }
            _ => return Err(other("unsupported member disambiguator")),
        };

        let anchor = match (parent.kind, kind) {
            (_, Kind::Method) => "method",
            (_, Kind::Const) => "associatedconstant",
            (_, Kind::Type) => "associatedtype",
            (Kind::Enum, Kind::Variant) => "variant",
            (Kind::Struct | Kind::Union, Kind::Field) => "structfield",
            _ => return Err(other("unsupported member for this kind of item")),
        };

        Ok(format!("{anchor}.{name}"))
    }

    /// The anchor of the member `name` of a trait. Its body decides whether a
    /// method is required or provided, so it is always looked into.
    fn trait_member(
        &mut self,
        parent: &Found,
        name: &str,
        link: &ItemLink<'_>,
    ) -> Result<String, Unresolved> {
        let wanted: &[Member] = match link.filter {
            Filter::Kinds(&[Kind::Fn, Kind::Method]) => &[Member::RequiredMethod, Member::Method],
            Filter::Kinds(&[Kind::Const]) => &[Member::Const],
            Filter::Kinds(&[Kind::Type]) | Filter::Kinds(TYPE_NS) => &[Member::Type],
            Filter::Any if link.suffix == Suffix::Parens => {
                &[Member::RequiredMethod, Member::Method]
            }
            Filter::Any => &[
                Member::RequiredMethod,
                Member::Method,
                Member::Const,
                Member::Type,
            ],
            _ => return Err(other("unsupported member disambiguator")),
        };

        let file = self.module_file(&parent.def)?;

        let members = file
            .scope(&parent.def.inline)
            .map(|scope| scope.members(&parent.def_name, name))
            .unwrap_or_default();

        let mut members = members.into_iter().filter(|m| wanted.contains(m));

        let anchor = match (members.next(), members.next()) {
            (Some(member), None) => match member {
                Member::RequiredMethod => "tymethod",
                Member::Method => "method",
                Member::Const => "associatedconstant",
                Member::Type => "associatedtype",
                Member::Variant | Member::Field => {
                    return Err(other("unsupported member for this kind of item"));
                }
            },
            (None, _) => {
                return Err(Unresolved::NotFound(format!(
                    "no matching member `{name}` declared in trait `{}`",
                    parent.def_name
                )));
            }
            (Some(_), Some(_)) => {
                return Err(other(format!(
                    "`{name}` is ambiguous, add a disambiguator such as `method@` or `type@`"
                )));
            }
        };

        Ok(format!("{anchor}.{name}"))
    }
}

enum Dest<'a> {
    Item(ItemLink<'a>),
    /// A destination which must not reach the README, with the reason why.
    Invalid(&'static str),
    Other,
}

fn classify(dest: &str) -> Dest<'_> {
    if let Some(link) = ItemLink::parse(dest) {
        return Dest::Item(link);
    }

    if dest.starts_with('#') || dest.is_empty() {
        return Dest::Other;
    }

    match str::parse::<Url>(dest) {
        Err(url::ParseError::RelativeUrlWithoutBase) => Dest::Invalid(RELATIVE),
        // Something like `crate::Foo-bar` parses as a URL with the scheme
        // `crate`.
        Ok(url)
            if dest
                .get(url.scheme().len()..)
                .is_some_and(|rest| rest.starts_with("::")) =>
        {
            Dest::Invalid(NOT_AN_ITEM)
        }
        _ => Dest::Other,
    }
}

const RELATIVE: &str = "relative links do not work from the README, use an absolute URL";
const NOT_AN_ITEM: &str = "this looks like an item path, but is not one that can be linked to";

/// Find the range of the link destination token in `source`, which starts
/// right after a `(` or `]:`.
fn dest_token(source: &str, start: usize) -> Option<Range<usize>> {
    let rest = source.get(start..)?;
    let start = start.checked_add(rest.len().saturating_sub(rest.trim_start().len()))?;
    let rest = source.get(start..)?;

    let len = if rest.starts_with('<') {
        rest.find('>')?.checked_add(1)?
    } else {
        rest.find(|c: char| c.is_whitespace() || c == ')')
            .unwrap_or(rest.len())
    };

    Some(start..start.checked_add(len)?)
}

fn strip_angle(token: &str) -> &str {
    token
        .strip_prefix('<')
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or(token)
}

fn item_callback(link: BrokenLink<'_>) -> Option<(CowStr<'_>, CowStr<'_>)> {
    ItemLink::parse(&link.reference)?;
    Some((link.reference, CowStr::Borrowed("")))
}

/// Rewrite intra-doc links in `markdown` into absolute docs.rs links.
pub(super) fn rewrite(
    markdown: &str,
    docs: &DocsRs<'_>,
    sources: &dyn Sources,
) -> Result<String, Vec<LinkError>> {
    let mut resolver = Resolver {
        docs,
        sources,
        cache: HashMap::new(),
    };

    let mut edits = Vec::<(Range<usize>, String)>::new();
    let mut errors = Vec::new();

    let parser = Parser::new_with_broken_link_callback(markdown, OPTIONS, Some(item_callback));

    // Labels which must not be given a new definition at the bottom of the
    // document, since that would change what other text means.
    let mut reserved = HashSet::new();

    let mut defs = parser
        .reference_definitions()
        .iter()
        .map(|(label, def)| {
            reserved.insert(normalize_label(label));
            (def.span.clone(), def.dest.to_string())
        })
        .collect::<Vec<_>>();

    defs.sort_by_key(|(span, _)| span.start);

    errors.extend(duplicate_definitions(
        markdown,
        &reserved,
        defs.iter().map(|(span, _)| span),
    ));

    for (span, dest) in defs {
        let link = match classify(&dest) {
            Dest::Item(link) => link,
            Dest::Invalid(reason) => {
                errors.push(LinkError {
                    offset: span.start,
                    link: dest,
                    reason: reason.to_owned(),
                });
                continue;
            }
            Dest::Other => continue,
        };

        let result = resolver
            .resolve(&link)
            .map_err(Unresolved::into_reason)
            .and_then(|url| {
                let token = markdown
                    .get(span.clone())
                    .and_then(|s| s.find("]:"))
                    .and_then(|colon| {
                        dest_token(markdown, span.start.checked_add(colon)?.checked_add(2)?)
                    })
                    .filter(|token| {
                        markdown.get(token.clone()).map(strip_angle) == Some(dest.as_str())
                    })
                    .ok_or_else(|| {
                        "the link definition is too complicated to rewrite".to_owned()
                    })?;

                edits.push((token, url));
                Ok(())
            });

        if let Err(reason) = result {
            errors.push(LinkError {
                offset: span.start,
                link: dest,
                reason,
            });
        }
    }

    let mut pending = Vec::new();

    for (event, range) in parser.into_offset_iter() {
        let Event::Start(Tag::Link {
            link_type,
            dest_url,
            ..
        }) = event
        else {
            continue;
        };

        let Some(source) = markdown.get(range.clone()) else {
            continue;
        };

        let link = match (link_type, classify(&dest_url)) {
            (
                LinkType::Inline
                | LinkType::ShortcutUnknown
                | LinkType::CollapsedUnknown
                | LinkType::ReferenceUnknown,
                Dest::Item(link),
            ) => link,
            (LinkType::Inline, Dest::Invalid(reason)) => {
                errors.push(LinkError {
                    offset: range.start,
                    link: dest_url.to_string(),
                    reason: reason.to_owned(),
                });
                continue;
            }
            _ => continue,
        };

        // Like rustdoc, every link which looks like an item path must resolve,
        // including bare words in brackets such as `[Foo]`, since otherwise
        // the README would show them as plain text.
        let url = match resolver.resolve(&link) {
            Ok(url) => url,
            Err(e) => {
                errors.push(LinkError {
                    offset: range.start,
                    link: source.to_owned(),
                    reason: e.into_reason(),
                });
                continue;
            }
        };

        let inline = inline_edit(markdown, link_type, &range, source, &dest_url, &url);
        let lifted = lifted_edit(markdown, link_type, &range, source, &dest_url);
        pending.push((range, source, url, inline, lifted));
    }

    // Definitions to add to the bottom of the document, in order of first
    // use, by normalized label.
    let mut lifted_defs = Vec::<(String, String)>::new();
    let mut lifted_urls = HashMap::<String, String>::new();

    for (range, source, url, inline, lifted) in pending {
        let lifted = lifted.filter(|(label, _)| {
            let normalized = normalize_label(label);

            if reserved.contains(&normalized) {
                return false;
            }

            match lifted_urls.get(&normalized) {
                Some(existing) => *existing == url,
                None => {
                    lifted_urls.insert(normalized, url.clone());
                    lifted_defs.push((label.clone(), url.clone()));
                    true
                }
            }
        });

        let edit = match lifted {
            Some((_, edit)) => Ok(edit),
            None => inline.map(Some).ok_or(()),
        };

        match edit {
            Ok(Some(edit)) => edits.push(edit),
            Ok(None) => {}
            Err(()) => errors.push(LinkError {
                offset: range.start,
                link: source.to_owned(),
                reason: "the link is too complicated to rewrite".to_owned(),
            }),
        }
    }

    if !errors.is_empty() {
        errors.sort_by_key(|e| e.offset);
        return Err(errors);
    }

    edits.sort_by_key(|(range, _)| range.start);

    let mut out = String::with_capacity(markdown.len());
    let mut at = 0;

    for (range, replacement) in edits {
        let Some(before) = markdown.get(at..range.start) else {
            continue;
        };

        out.push_str(before);
        out.push_str(&replacement);
        at = range.end;
    }

    out.push_str(markdown.get(at..).unwrap_or_default());

    append_definitions(&mut out, lifted_defs);
    Ok(out)
}

/// The label of a line which is a whole one-line link reference definition.
fn definition_label(line: &str) -> Option<&str> {
    let indent = line
        .len()
        .saturating_sub(line.trim_start_matches(' ').len());

    if indent > 3 {
        return None;
    }

    let rest = line.trim_start().strip_prefix('[')?;
    let (label, rest) = rest.split_once("]:")?;

    if label.trim().is_empty() || label.contains(['[', ']']) || rest.trim().is_empty() {
        return None;
    }

    Some(label)
}

/// Add definitions at the bottom of the document. When it already ends in a
/// block of definitions, each one goes into it before the first definition
/// whose label sorts after it, otherwise they make a new block in order.
fn append_definitions(out: &mut String, defs: Vec<(String, String)>) {
    if defs.is_empty() {
        return;
    }

    out.truncate(out.trim_end().len());

    let lines = out.split('\n').collect::<Vec<_>>();
    let block = lines
        .iter()
        .rev()
        .take_while(|line| definition_label(line).is_some())
        .count();

    let start = lines.len().saturating_sub(block);

    // The block must stand on its own, after a blank line or at the start.
    let block = if start == 0
        || lines
            .get(start.saturating_sub(1))
            .is_some_and(|l| l.trim().is_empty())
    {
        block
    } else {
        0
    };

    if block == 0 {
        out.push_str("\n\n");

        for (label, url) in defs {
            out.push_str(&format!("[{label}]: {url}\n"));
        }

        return;
    }

    let start = lines.len().saturating_sub(block);

    let mut entries = lines
        .get(start..)
        .unwrap_or_default()
        .iter()
        .map(|line| {
            let key = definition_label(line)
                .map(normalize_label)
                .unwrap_or_default();
            (key, (*line).to_owned())
        })
        .collect::<Vec<_>>();

    let mut defs = defs
        .into_iter()
        .map(|(label, url)| (normalize_label(&label), format!("[{label}]: {url}")))
        .collect::<Vec<_>>();

    defs.sort();

    for (key, line) in defs {
        let at = entries
            .iter()
            .position(|(existing, _)| *existing > key)
            .unwrap_or(entries.len());

        entries.insert(at, (key, line));
    }

    let head = lines.get(..start).unwrap_or_default().join("\n");
    let mut text = head;
    text.push('\n');

    for (_, line) in entries {
        text.push_str(&line);
        text.push('\n');
    }

    *out = text;
}

/// Options the documentation is parsed with. Task list markers such as
/// `[x]` are not links, as with rustdoc.
const OPTIONS: Options = Options::ENABLE_TASKLISTS;

/// Find definitions of labels which are already defined. Only the first
/// definition of a label counts, so later ones are dropped by the parser and
/// would be copied to the README unchanged.
fn duplicate_definitions<'a>(
    markdown: &str,
    labels: &HashSet<String>,
    defs: impl IntoIterator<Item = &'a Range<usize>>,
) -> Vec<LinkError> {
    // Everything which is not a definition the parser knows of or a leaf
    // block, such as a paragraph or code block, is either whitespace, the
    // markers of container blocks, or an ignored definition.
    let mut covered = defs.into_iter().cloned().collect::<Vec<_>>();

    for (event, range) in Parser::new_ext(markdown, OPTIONS).into_offset_iter() {
        match event {
            Event::Start(
                Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::CodeBlock(..)
                | Tag::HtmlBlock
                | Tag::Table(..),
            )
            | Event::Rule
            | Event::Html(..) => covered.push(range),
            _ => {}
        }
    }

    let mut errors = Vec::new();
    let mut offset = 0usize;

    for line in markdown.split_inclusive('\n') {
        let start = offset;
        offset = offset.saturating_add(line.len());

        let Some((index, label)) = marked_definition_label(line) else {
            continue;
        };

        let at = start.saturating_add(index);

        if covered.iter().any(|range| range.contains(&at)) {
            continue;
        }

        if labels.contains(&normalize_label(label)) {
            errors.push(LinkError {
                offset: start,
                link: line.trim().to_owned(),
                reason: format!("the label [{label}] is already defined above, so this definition is ignored (labels are case-insensitive), use an inline link instead"),
            });
        }
    }

    errors
}

/// The label of a line which looks like a link reference definition, after
/// any block quote and list item markers, and where its `[` is in the line.
fn marked_definition_label(line: &str) -> Option<(usize, &str)> {
    let mut rest = line.trim_start();

    loop {
        if let Some(r) = rest.strip_prefix('>') {
            rest = r.trim_start();
            continue;
        }

        let digits = rest
            .len()
            .saturating_sub(rest.trim_start_matches(|c: char| c.is_ascii_digit()).len());

        let marker = match rest.get(digits..)?.chars().next() {
            Some('-' | '*' | '+') if digits == 0 => 1,
            Some('.' | ')') if digits > 0 => digits.saturating_add(1),
            _ => break,
        };

        match rest.get(marker..) {
            Some(r) if r.starts_with(char::is_whitespace) => rest = r.trim_start(),
            _ => break,
        }
    }

    let (label, after) = rest.strip_prefix('[')?.split_once(']')?;

    if !after.starts_with(':') || label.contains('[') || label.trim().is_empty() {
        return None;
    }

    Some((line.len().saturating_sub(rest.len()), label))
}

/// Normalize a link label the way CommonMark matches them: case-insensitive
/// with consecutive whitespace collapsed.
fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The label of a reference link with an unknown reference, as written.
fn reference_label(link_type: LinkType, source: &str) -> Option<&str> {
    let label = match link_type {
        LinkType::ShortcutUnknown => source.strip_prefix('[')?.strip_suffix(']')?,
        LinkType::CollapsedUnknown => {
            let source = source.strip_suffix("[]").unwrap_or(source);
            source.strip_prefix('[')?.strip_suffix(']')?
        }
        LinkType::ReferenceUnknown => {
            let index = source.rfind("][")?;
            source.get(index.checked_add(2)?..)?.strip_suffix(']')?
        }
        _ => return None,
    };

    let valid = !label.trim().is_empty() && !label.contains(['[', ']']);
    valid.then_some(label)
}

/// The edit which puts the docs.rs URL in place of the link destination.
fn inline_edit(
    markdown: &str,
    link_type: LinkType,
    range: &Range<usize>,
    source: &str,
    dest_url: &str,
    url: &str,
) -> Option<(Range<usize>, String)> {
    match link_type {
        LinkType::Inline => source.rfind("](").and_then(|index| {
            let token = dest_token(markdown, range.start.checked_add(index)?.checked_add(2)?)?;
            (markdown.get(token.clone()).map(strip_angle) == Some(dest_url))
                .then(|| (token, url.to_owned()))
        }),
        LinkType::ShortcutUnknown => Some((range.end..range.end, format!("({url})"))),
        // The range of a collapsed link might not include the trailing `[]`.
        LinkType::CollapsedUnknown => match source.strip_suffix("[]") {
            Some(rest) => Some(range.start.saturating_add(rest.len())..range.end),
            None => markdown
                .get(range.end..)
                .is_some_and(|rest| rest.starts_with("[]"))
                .then(|| range.end..range.end.saturating_add(2)),
        }
        .map(|range| (range, format!("({url})"))),
        _ => source.rfind("][").map(|index| {
            let start = range.start.saturating_add(index).saturating_add(1);
            (start..range.end, format!("({url})"))
        }),
    }
}

/// The label for a link which keeps its reference form with a definition
/// at the bottom of the document, and the edit needed to put it in reference
/// form, if any.
fn lifted_edit(
    markdown: &str,
    link_type: LinkType,
    range: &Range<usize>,
    source: &str,
    dest_url: &str,
) -> Option<(String, Option<(Range<usize>, String)>)> {
    if link_type != LinkType::Inline {
        return Some((reference_label(link_type, source)?.to_owned(), None));
    }

    let index = source.rfind("](")?;
    let token = dest_token(markdown, range.start.checked_add(index)?.checked_add(2)?)?;
    let label = markdown.get(token.clone()).map(strip_angle)?;

    // Only lift links where the destination is all there is, so that a
    // title is not lost.
    let rest = markdown.get(token.end..range.end)?;

    if label != dest_url || rest.trim_start() != ")" || label.contains(['[', ']']) {
        return None;
    }

    let start = range.start.checked_add(index)?.checked_add(1)?;
    Some((
        label.to_owned(),
        Some((start..range.end, format!("[{label}]"))),
    ))
}
