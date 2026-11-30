/// A configurable variable under `[feature.<id>]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FeatureVar {
    pub(crate) name: &'static str,
    pub(crate) default: &'static str,
    pub(crate) values: &'static [&'static str],
    pub(crate) description: &'static str,
}

/// A named kick check feature that can be enabled or disabled via `features = [...]`
/// and configured via `[feature.<id>]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Feature {
    pub(crate) id: &'static str,
    pub(crate) default_enabled: bool,
    pub(crate) summary: &'static str,
    pub(crate) docs: &'static str,
    pub(crate) vars: &'static [FeatureVar],
}

pub(crate) const CI: &str = "ci";
pub(crate) const README: &str = "readme";
pub(crate) const CI_FEATURE_EXISTS: &str = "ci-feature-exists";
pub(crate) const CI_FEATURE_COMBOS: &str = "ci-feature-combos";
pub(crate) const CI_NON_LIB_FEATURE_COMBOS: &str = "ci-non-lib-feature-combos";
pub(crate) const CI_NON_LIB_ALL_FEATURES: &str = "ci-non-lib-all-features";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FeatureLevel {
    #[default]
    Standard,
    Pedantic,
}

impl FeatureLevel {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "standard" => Some(Self::Standard),
            "pedantic" => Some(Self::Pedantic),
            _ => None,
        }
    }
}

const CI_FEATURE_COMBOS_VARS: &[FeatureVar] = &[FeatureVar {
    name: "level",
    default: "standard",
    values: &["standard", "pedantic"],
    description: "Controls strictness: `standard` checks workflows that already run `--lib` or featured builds; `pedantic` also warns when a workflow has no `--lib` feature builds at all.",
}];

pub(crate) const ALL: &[Feature] = &[
    Feature {
        id: CI,
        default_enabled: true,
        summary: "Check GitHub Actions workflows.",
        docs: "\
Validates GitHub Actions workflows under `.github/workflows/`: action versions,
MSRV matrix/toolchain alignment, `on:` triggers, and cargo feature checks.

Disabling `ci` skips all workflow checks, including all `ci-*` features.",
        vars: &[],
    },
    Feature {
        id: CI_FEATURE_EXISTS,
        default_enabled: true,
        summary: "Verify cargo features referenced in CI exist in Cargo.toml.",
        docs: "\
Inspects every `cargo` invocation across all jobs in a workflow. Warns when
`--features` / `-F` names a feature that is not defined in `Cargo.toml`, or
when `--all-features` / `--no-default-features` is used on a crate that defines
no features.",
        vars: &[],
    },
    Feature {
        id: CI_FEATURE_COMBOS,
        default_enabled: true,
        summary: "Check `--lib` feature combination coverage across all CI jobs.",
        docs: "\
Aggregates all `cargo build --lib` and `cargo check --lib` commands across every
job in a workflow (ignoring tests and non-`--lib` targets) and verifies that:

- `--no-default-features` (empty features) is built,
- `--all-features` is built, and
- when the crate defines more than one feature, each feature is covered in at
  least one `--lib` build.

Suggests concrete `cargo check --lib` / `cargo build --lib` commands for any
missing coverage.",
        vars: CI_FEATURE_COMBOS_VARS,
    },
    Feature {
        id: CI_NON_LIB_FEATURE_COMBOS,
        default_enabled: true,
        summary: "Warn when tests or non-`--lib` builds use feature combinations.",
        docs: "\
Warns when `cargo test` or any non-`--lib` `cargo build`, `cargo check`, or
`cargo clippy` command uses `--no-default-features` or `--features` / `-F` on a
crate that defines features.

Only `--lib` builds are part of the downstream feature-combination contract;
tests and other targets should run with `--all-features` instead.",
        vars: &[],
    },
    Feature {
        id: CI_NON_LIB_ALL_FEATURES,
        default_enabled: true,
        summary: "Warn when tests or non-`--lib` builds omit `--all-features`.",
        docs: "\
Warns when `cargo test` or any non-`--lib` `cargo build`, `cargo check`, or
`cargo clippy` command runs without `--all-features` on a crate that defines
features (plain `cargo build --release` artifact builds are excluded).

Running tests and non-`--lib` targets with `--all-features` ensures that
feature-gated tests and targets are always compiled and executed.",
        vars: &[],
    },
    Feature {
        id: README,
        default_enabled: true,
        summary: "Check and generate README.md from crate documentation.",
        docs: "\
Generates `README.md` from crate-level `//!` documentation, rewriting rustdoc
item links to docs.rs URLs, maintaining badges and wordmarks, and checking for
toplevel headings and formatting issues.",
        vars: &[],
    },
];

pub(crate) fn get(id: &str) -> Option<&'static Feature> {
    ALL.iter().find(|f| f.id == id)
}

impl Feature {
    pub(crate) fn var(&self, name: &str) -> Option<&'static FeatureVar> {
        self.vars.iter().find(|v| v.name == name)
    }
}
