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
pub(crate) const CI_FEATURE_EXISTS_FIX: &str = "ci-feature-exists-fix";
pub(crate) const CI_FEATURE_COMBOS: &str = "ci-feature-combos";
pub(crate) const CI_FEATURE_MATRIX: &str = "ci-feature-matrix";
pub(crate) const CI_NON_LIB_FEATURE_COMBOS: &str = "ci-non-lib-feature-combos";
pub(crate) const CI_NON_LIB_FEATURE_COMBOS_FIX: &str = "ci-non-lib-feature-combos-fix";
pub(crate) const CI_NON_LIB_ALL_FEATURES: &str = "ci-non-lib-all-features";
pub(crate) const CI_DENY_WARNINGS: &str = "ci-deny-warnings";
pub(crate) const CI_NO_MANUAL_DENY_WARNINGS: &str = "ci-no-manual-deny-warnings";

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
no features.

Enable `ci-feature-exists-fix` to automatically remove unknown features from
matrix entries or `--features` lists.",
        vars: &[],
    },
    Feature {
        id: CI_FEATURE_EXISTS_FIX,
        default_enabled: false,
        summary: "Remove unknown cargo features from CI workflows.",
        docs: "\
Opt-in auto-fix for `ci-feature-exists`. Automatically removes unknown features
from `strategy.matrix` lists and `--features` / `-F` arguments.

Disabled by default because an unknown feature name may be a typo rather than a
deleted feature.",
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

Stages workflow edits for unambiguous additions (appending missing `--lib` steps
to an existing `--lib` job, or appending uncovered features to an existing
feature matrix). Enable `ci-feature-matrix` to also insert a new `feature`
matrix job when many features are uncovered.",
        vars: CI_FEATURE_COMBOS_VARS,
    },
    Feature {
        id: CI_FEATURE_MATRIX,
        default_enabled: false,
        summary: "Insert a `feature` matrix job when many features are uncovered.",
        docs: "\
Opt-in auto-fix for `ci-feature-combos`. When a workflow has more than two
uncovered features and no existing feature matrix job, inserts a `feature`
matrix job running `cargo check --lib --no-default-features --features ${{ matrix.feature }}`.

Disabled by default because adding a new CI job is opinionated.",
        vars: &[],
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
tests and other targets should run with `--all-features` instead. Enable
`ci-non-lib-feature-combos-fix` to automatically rewrite or remove these steps.",
        vars: &[],
    },
    Feature {
        id: CI_NON_LIB_FEATURE_COMBOS_FIX,
        default_enabled: false,
        summary: "Rewrite or remove non-`--lib` commands that use feature combinations.",
        docs: "\
Opt-in auto-fix for `ci-non-lib-feature-combos`. Adds `--lib` to non-`--lib`
`cargo build` / `cargo check` commands that specify feature combinations, and
removes redundant `cargo test` feature-combo steps (or switches them to
`--all-features` when no `--all-features` test step exists in the job).

Disabled by default because the intended replacement can be ambiguous.",
        vars: &[],
    },
    Feature {
        id: CI_NON_LIB_ALL_FEATURES,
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
    Feature {
        id: CI_DENY_WARNINGS,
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
    Feature {
        id: CI_NO_MANUAL_DENY_WARNINGS,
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
