/// Expected TOML value kind for a [`LintVar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LintVarKind {
    String,
    StringList,
}

/// A configurable variable under `[lint.<id>]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LintVar {
    pub(crate) name: &'static str,
    pub(crate) kind: LintVarKind,
    pub(crate) default: &'static str,
    pub(crate) values: &'static [&'static str],
    pub(crate) description: &'static str,
}

/// What a [`Lint`] checks, which is what it can be configured for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LintScope {
    /// It checks the repo as a whole.
    Repo,
    /// It checks each crate, so it can be used in `[crate.<name>]`.
    Crate,
}

/// A named kick check lint that can be enabled or disabled via `lints = [...]`
/// and configured via `[lint.<id>]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lint {
    pub(crate) id: &'static str,
    pub(crate) scope: LintScope,
    pub(crate) default_enabled: bool,
    pub(crate) summary: &'static str,
    pub(crate) docs: &'static str,
    pub(crate) vars: &'static [LintVar],
}

pub(crate) const CI: &str = "ci";
pub(crate) const CI_ACTION_VERSIONS: &str = "ci-action-versions";
pub(crate) const CARGO_DOCUMENTATION: &str = "cargo-documentation";
pub(crate) const README: &str = "readme";
pub(crate) const CONFIG: &str = "config";
pub(crate) const CI_FEATURE_EXISTS: &str = "ci-feature-exists";
pub(crate) const CI_FEATURE_EXISTS_FIX: &str = "ci-feature-exists-fix";
pub(crate) const CI_FEATURE_COMBOS: &str = "ci-feature-combos";
pub(crate) const CI_FEATURE_MATRIX: &str = "ci-feature-matrix";
pub(crate) const CI_NON_LIB_FEATURE_COMBOS: &str = "ci-non-lib-feature-combos";
pub(crate) const CI_NON_LIB_FEATURE_COMBOS_FIX: &str = "ci-non-lib-feature-combos-fix";
pub(crate) const CI_NON_LIB_ALL_FEATURES: &str = "ci-non-lib-all-features";
pub(crate) const CI_DENY_WARNINGS: &str = "ci-deny-warnings";
pub(crate) const CI_NO_MANUAL_DENY_WARNINGS: &str = "ci-no-manual-deny-warnings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LintLevel {
    #[default]
    Standard,
    Pedantic,
}

impl LintLevel {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "standard" => Some(Self::Standard),
            "pedantic" => Some(Self::Pedantic),
            _ => None,
        }
    }
}

const CI_ACTION_VERSIONS_VARS: &[LintVar] = &[LintVar {
    name: "exclude",
    kind: LintVarKind::StringList,
    default: "[]",
    values: &[],
    description: "Actions (as `owner/repo` or `owner/repo/path`) excluded from latest action version checks (e.g. `[\"dtolnay/rust-toolchain\"]`).",
}];

const CARGO_DOCUMENTATION_VARS: &[LintVar] = &[LintVar {
    name: "existing",
    kind: LintVarKind::String,
    default: "keep",
    values: &["keep", "replace"],
    description: "What to do with a link which is already set to something else: `keep` leaves it as it is; `replace` changes it to the configured `documentation`.",
}];

const CI_FEATURE_COMBOS_VARS: &[LintVar] = &[
    LintVar {
        name: "level",
        kind: LintVarKind::String,
        default: "standard",
        values: &["standard", "pedantic"],
        description: "Controls strictness: `standard` checks workflows that already run `--lib` or featured builds; `pedantic` also warns when a workflow has no `--lib` feature builds at all.",
    },
    LintVar {
        name: "required_features",
        kind: LintVarKind::StringList,
        default: "[]",
        values: &[],
        description: "Features always required for the crate to compile (e.g. `[\"alloc\"]`). When set, bare `--no-default-features` is not checked; the minimal `--lib` build and per-feature builds include these features.",
    },
];

pub(crate) const ALL: &[Lint] = &[
    Lint {
        id: CI,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Check GitHub Actions workflows.",
        docs: "\
Validates GitHub Actions workflows under `.github/workflows/`: action versions,
MSRV matrix/toolchain alignment, `on:` triggers, and cargo feature checks.

Disabling `ci` skips all workflow checks, including all `ci-*` lints.",
        vars: &[],
    },
    Lint {
        id: CI_ACTION_VERSIONS,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Upgrade GitHub Actions in workflows to their latest versions.",
        docs: "\
Checks `uses:` entries in `.github/workflows/` against the latest cached
action versions (and any configured `[actions.latest]` overrides) and stages
workflow edits to upgrade outdated actions, keeping their ref style (major
`vN` or semver `vX.Y.Z`).

Use `exclude` under `[lint.ci-action-versions]` to exclude actions whose ref
is not an action version (such as `dtolnay/rust-toolchain`).",
        vars: CI_ACTION_VERSIONS_VARS,
    },
    Lint {
        id: CI_FEATURE_EXISTS,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Verify cargo features referenced in CI exist in Cargo.toml.",
        docs: "\
Inspects every `cargo` invocation across all jobs in a workflow. Warns when
`--features` / `-F` names a feature that is not defined in `Cargo.toml`, or
when `--all-features` / `--no-default-features` is used on a crate that defines
no features.

Enable `ci-feature-exists-fix` to automatically remove unknown features from
matrix entries or `--features` lists.",
        vars: &[],
    },
    Lint {
        id: CI_FEATURE_EXISTS_FIX,
        scope: LintScope::Repo,
        default_enabled: false,
        summary: "Remove unknown cargo features from CI workflows.",
        docs: "\
Opt-in auto-fix for `ci-feature-exists`. Automatically removes unknown features
from `strategy.matrix` lists and `--features` / `-F` arguments.

Disabled by default because an unknown feature name may be a typo rather than a
deleted feature.",
        vars: &[],
    },
    Lint {
        id: CI_FEATURE_COMBOS,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Check `--lib` feature combination coverage across all CI jobs.",
        docs: "\
Aggregates all `cargo build --lib` and `cargo check --lib` commands across every
job in a workflow (ignoring tests, non-`--lib` targets, and jobs named `msrv`
pinned to a specific Rust version) and verifies that:

- `--no-default-features` (empty features) is built,
- `--all-features` is built, and
- when the crate defines more than one feature, each feature is covered in at
  least one `--lib` build.

MSRV jobs (named `msrv` and pinned to a specific Rust version) are excluded
from feature-combination coverage and checked to always build with `--lib`
(and `--all-features` when the crate defines features).

Stages workflow edits for unambiguous additions (appending missing `--lib` steps
to an existing `--lib` job, or appending uncovered features to an existing
feature matrix). Enable `ci-feature-matrix` to also insert a new `feature`
matrix job when many features are uncovered.",
        vars: CI_FEATURE_COMBOS_VARS,
    },
    Lint {
        id: CI_FEATURE_MATRIX,
        scope: LintScope::Repo,
        default_enabled: false,
        summary: "Insert a `feature` matrix job when many features are uncovered.",
        docs: "\
Opt-in auto-fix for `ci-feature-combos`. When a workflow has more than two
uncovered features and no existing feature matrix job, inserts a `feature`
matrix job running `cargo check --lib --no-default-features --features ${{ matrix.feature }}`.

Disabled by default because adding a new CI job is opinionated.",
        vars: &[],
    },
    Lint {
        id: CI_NON_LIB_FEATURE_COMBOS,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Warn when tests or non-`--lib` builds use feature combinations.",
        docs: "\
Warns when `cargo test` or any non-`--lib` `cargo build`, `cargo check`, or
`cargo clippy` command uses `--no-default-features` or `--features` / `-F` on a
crate that defines features.

Only `--lib` builds are part of the downstream feature-combination contract;
tests and other targets should run with `--all-features` instead. Enable
`ci-non-lib-feature-combos-fix` to automatically rewrite or remove these steps.",
        vars: &[],
    },
    Lint {
        id: CI_NON_LIB_FEATURE_COMBOS_FIX,
        scope: LintScope::Repo,
        default_enabled: false,
        summary: "Rewrite or remove non-`--lib` commands that use feature combinations.",
        docs: "\
Opt-in auto-fix for `ci-non-lib-feature-combos`. Replaces the target selection
of non-`--lib` `cargo build` / `cargo check` commands that specify feature
combinations (such as `--all-targets`) with `--lib`, and removes redundant
`cargo test` feature-combo steps (or switches them to `--all-features` when no
`--all-features` test step exists in the job).

Disabled by default because the intended replacement can be ambiguous.",
        vars: &[],
    },
    Lint {
        id: CI_NON_LIB_ALL_FEATURES,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Warn when tests or non-`--lib` builds omit `--all-features`.",
        docs: "\
Checks that `cargo test` and non-`--lib` `cargo build`, `cargo check`, and
`cargo clippy` commands run with `--all-features` on a crate that defines
features (plain `cargo build --release` artifact builds are excluded), and
stages workflow edits to add `--all-features` where unambiguous.

Running tests and non-`--lib` targets with `--all-features` ensures that
feature-gated tests and targets are always compiled and executed.",
        vars: &[],
    },
    Lint {
        id: CI_DENY_WARNINGS,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Require top-level `RUSTFLAGS` and `RUSTDOCFLAGS` to deny warnings in CI.",
        docs: "\
Checks that GitHub Actions workflows running Rust build, check, test, clippy,
or doc commands define top-level `env.RUSTFLAGS` and `env.RUSTDOCFLAGS` with
`-D warnings`.

Stages workflow edits to add a top-level `env:` block, insert missing
`RUSTFLAGS` / `RUSTDOCFLAGS` entries, or append `-D warnings` to existing flags
without clobbering other entries. Workflows without Rust CI builds (such as
pages/deploy or release-only workflows) are skipped.",
        vars: &[],
    },
    Lint {
        id: CI_NO_MANUAL_DENY_WARNINGS,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Remove manual `-D warnings` flags from CI cargo commands.",
        docs: "\
Detects manual warning-denial flags (`-D warnings`, `-Dwarnings`,
`--deny warnings`, `--deny=warnings`) passed after `--` to `cargo clippy`,
`cargo rustc`, or `cargo rustdoc` commands in CI workflows.

Stages workflow edits to remove these manual flags (along with a trailing `--`
when no other arguments remain) in favor of global `RUSTFLAGS` and
`RUSTDOCFLAGS` environment variables.",
        vars: &[],
    },
    Lint {
        id: CARGO_DOCUMENTATION,
        scope: LintScope::Crate,
        default_enabled: true,
        summary: "Set a missing `package.documentation` in Cargo.toml.",
        docs: "\
Sets `package.documentation` in the `Cargo.toml` of published crates to the
`documentation` configured in `Kick.toml`, if the crate has none. Without a
configured `documentation` this does nothing.

A link which is already set is kept, unless `existing = \"replace\"` is set under
`[lint.cargo-documentation]`. One inherited with `documentation.workspace = true`
is always kept.",
        vars: CARGO_DOCUMENTATION_VARS,
    },
    Lint {
        id: README,
        scope: LintScope::Crate,
        default_enabled: true,
        summary: "Check and generate README.md from crate documentation.",
        docs: "\
Generates `README.md` from crate-level `//!` documentation, rewriting rustdoc
item links to docs.rs URLs, maintaining badges and wordmarks, and checking for
toplevel headings and formatting issues.",
        vars: &[],
    },
    Lint {
        id: CONFIG,
        scope: LintScope::Repo,
        default_enabled: true,
        summary: "Update an outdated `Kick.toml` to the latest version.",
        docs: "\
Updates the `Kick.toml` files of the project which are in an older format than
the latest one, which is what the `kick` key at the top of the file says. This
adds the key, and converts the templates in the file and the ones it refers to.

The global configuration is not part of a project, use `kick config fix` to
update it.",
        vars: &[],
    },
];

pub(crate) fn get(id: &str) -> Option<&'static Lint> {
    ALL.iter().find(|l| l.id == id)
}

impl Lint {
    pub(crate) fn var(&self, name: &str) -> Option<&'static LintVar> {
        self.vars.iter().find(|v| v.name == name)
    }
}
