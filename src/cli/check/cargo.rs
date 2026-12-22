use std::fmt;

use crate::error::Result;
use musli::{Decode, Encode};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::cargo::rust_version::NO_PUBLISH_VERSION_OMIT;
use crate::cargo::{self, Manifest, Package, PackageMut, RustVersion};
use crate::changes::{CargoIssue, Change};
use crate::ctxt::Ctxt;
use crate::model::UpdateParams;
use crate::version_groups::{self, PackageVersion};
use crate::workspace::Crates;

macro_rules! cargo_keys {
    ($($ident:ident => $name:literal = $tag:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Encode, Decode)]
        #[serde(tag = "kind")]
        #[musli(name(type = usize))]
        pub(crate) enum CargoKey {
            $(#[musli(name = $tag)] $ident,)*
        }

        impl fmt::Display for CargoKey {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(CargoKey::$ident { .. } => write!(f, $name),)*
                }
            }
        }

        pub(crate) fn cargo_key(key: &str) -> Option<CargoKey> {
            match key {
                $($name => Some(CargoKey::$ident),)*
                _ => None,
            }
        }
    };
}

// Order from: https://doc.rust-lang.org/cargo/reference/manifest.html
//
// Keys sort in the order they are listed. The number is how a key is encoded
// in staged changes, so it must never change for an existing key: give a new
// key the next unused number.
cargo_keys! {
    Name => "name" = 0,
    Version => "version" = 1,
    Authors => "authors" = 2,
    Edition => "edition" = 3,
    RustVersion => "rust-version" = 4,
    Description => "description" = 5,
    Documentation => "documentation" = 6,
    Readme => "readme" = 7,
    Homepage => "homepage" = 8,
    Repository => "repository" = 9,
    License => "license" = 10,
    Keywords => "keywords" = 11,
    Categories => "categories" = 12,
    Publish => "publish" = 14,
    Resolver => "resolver" = 13,
}

/// Set the documentation link if there is none, or if it should be replaced.
///
/// A link inherited from the workspace is never touched.
fn update_documentation(
    package: &mut PackageMut<'_>,
    update: &UpdateParams<'_>,
) -> Result<Option<CargoIssue>> {
    let Some(documentation) = update.documentation else {
        return Ok(None);
    };

    let issue = match package.as_ref().table().get("documentation") {
        None => CargoIssue::MissingPackageDocumentation,
        Some(value) => match value.as_str() {
            Some("") => CargoIssue::MissingPackageDocumentation,
            Some(value) if update.replace_documentation && value != documentation => {
                CargoIssue::WrongPackageDocumentation
            }
            _ => return Ok(None),
        },
    };

    package.insert_documentation(documentation)?;
    Ok(Some(issue))
}

/// An issue with the value of `field`, which is one with
/// `[workspace.package]` if the field is inherited.
fn field_issue(package: Package<'_>, field: &str, issue: CargoIssue) -> CargoIssue {
    if package.inherits(field) {
        issue.inherited()
    } else {
        issue
    }
}

/// Validate the main `Cargo.toml`.
///
/// Issues with a field which is inherited are only reported, since its value
/// in `[workspace.package]` is shared with other packages.
pub(crate) fn work_cargo_toml(
    cx: &Ctxt<'_>,
    crates: &Crates,
    manifest: &Manifest,
    update: &UpdateParams<'_>,
    rust_version: Option<RustVersion>,
    group_version: Option<&Version>,
) -> Result<()> {
    let (issues, cargo) = cargo_toml_issues(crates, manifest, update, rust_version, group_version)?;

    if !issues.is_empty() {
        cx.change(Change::CargoTomlIssues {
            path: manifest.path().to_owned(),
            cargo,
            issues,
        })?;
    }

    Ok(())
}

/// Find the issues of a manifest, and the manifest with those fixed which can
/// be.
#[allow(clippy::collapsible_else_if, clippy::collapsible_if)]
fn cargo_toml_issues(
    crates: &Crates,
    manifest: &Manifest,
    update: &UpdateParams<'_>,
    rust_version: Option<RustVersion>,
    group_version: Option<&Version>,
) -> Result<(Vec<CargoIssue>, Option<Manifest>)> {
    let mut modified_manifest = manifest.clone();
    let mut package = modified_manifest.ensure_package_mut()?;
    let mut issues = Vec::new();
    let mut changed = false;

    macro_rules! check {
        ($get:ident, $insert:ident, $missing:ident, $wrong:ident) => {
            if let Some(update) = update.$get {
                let issue = match package.as_ref().$get(crates) {
                    None => Some(CargoIssue::$missing),
                    Some(value) if value != update => Some(CargoIssue::$wrong),
                    Some(..) => None,
                };

                if let Some(issue) = issue {
                    if package.as_ref().inherits(stringify!($get)) {
                        issues.push(issue.inherited());
                    } else {
                        package.$insert(update)?;
                        issues.push(issue);
                        changed = true;
                    }
                }
            }
        };
    }

    if package.as_ref().is_publish(crates) {
        check! {
            license,
            insert_license,
            MissingPackageLicense,
            WrongPackageLicense
        };

        check! {
            readme,
            insert_readme,
            MissingPackageReadme,
            WrongPackageReadme
        };

        check! {
            repository,
            insert_repository,
            MissingPackageRepository,
            WrongPackageRepository
        };

        // Cargo warns when `package.homepage` is the same as
        // `package.repository`, so remove it if it is redundant.
        if let (Some(homepage), Some(repository)) = (
            package.as_ref().homepage(crates),
            package.as_ref().repository(crates),
        ) {
            if homepage.trim_end_matches('/') == repository.trim_end_matches('/') {
                if package.as_ref().inherits("homepage") {
                    issues.push(CargoIssue::RedundantPackageHomepage.inherited());
                } else {
                    package.remove_homepage();
                    issues.push(CargoIssue::RedundantPackageHomepage);
                    changed = true;
                }
            }
        }

        if let Some(issue) = update_documentation(&mut package, update)? {
            issues.push(issue);
            changed = true;
        }

        if package
            .as_ref()
            .description(crates)
            .filter(|d| !d.is_empty())
            .is_none()
        {
            issues.push(field_issue(
                package.as_ref(),
                "description",
                CargoIssue::PackageDescription,
            ));
        }

        if package
            .as_ref()
            .categories(crates)
            .filter(|value| !value.is_empty())
            .is_none()
        {
            issues.push(field_issue(
                package.as_ref(),
                "categories",
                CargoIssue::PackageCategories,
            ));
        }

        if package
            .as_ref()
            .keywords(crates)
            .filter(|value| !value.is_empty())
            .is_none()
        {
            issues.push(field_issue(
                package.as_ref(),
                "keywords",
                CargoIssue::PackageKeywords,
            ));
        }

        if package
            .as_ref()
            .authors(crates)
            .filter(|authors| !authors.is_empty())
            .is_none()
        {
            if package.as_ref().inherits("authors") {
                issues.push(CargoIssue::PackageAuthorsEmpty.inherited());
            } else {
                issues.push(CargoIssue::PackageAuthorsEmpty);
                changed = true;
                package.insert_authors(update.authors.to_vec())?;
            }
        }
    } else {
        if matches!(rust_version, Some(rust_version) if rust_version >= NO_PUBLISH_VERSION_OMIT) {
            if package
                .as_ref()
                .version()
                .filter(|d| !d.is_empty())
                .is_some()
            {
                issues.push(CargoIssue::NoPublishVersion);
                changed = true;
                modified_manifest.ensure_package_mut()?.remove_version();
            }
        }
    }

    // Sort categories and keywords even if the package is not published.
    {
        let mut package = modified_manifest.ensure_package_mut()?;

        if let Some(categories) = package.as_ref().categories(crates) {
            let categories = categories
                .iter()
                .flat_map(|v| Some(v.as_str()?.to_owned()))
                .collect::<Vec<_>>();
            let mut sorted = categories.clone();
            sorted.sort();

            if categories != sorted {
                if package.as_ref().inherits("categories") {
                    issues.push(CargoIssue::PackageCategoriesNotSorted.inherited());
                } else {
                    issues.push(CargoIssue::PackageCategoriesNotSorted);
                    changed = true;
                    package.insert_categories(sorted)?;
                }
            }
        }

        if let Some(keywords) = package.as_ref().keywords(crates) {
            let keywords = keywords
                .iter()
                .flat_map(|v| Some(v.as_str()?.to_owned()))
                .collect::<Vec<_>>();
            let mut sorted = keywords.clone();
            sorted.sort();

            if keywords != sorted {
                if package.as_ref().inherits("keywords") {
                    issues.push(CargoIssue::PackageKeywordsNotSorted.inherited());
                } else {
                    issues.push(CargoIssue::PackageKeywordsNotSorted);
                    changed = true;
                    package.insert_keywords(sorted)?;
                }
            }
        }
    }

    if let Some(expected) = group_version {
        let mut package = modified_manifest.ensure_package_mut()?;
        let expected_string = expected.to_string();

        match version_groups::package_version(
            package.as_ref(),
            version_groups::workspace_version(crates)?.as_ref(),
        )? {
            PackageVersion::Explicit(actual) => {
                issues.push(CargoIssue::VersionGroupMismatch {
                    actual: actual.to_string(),
                    expected: expected_string.clone(),
                });
                package.set_version(&expected_string);
                changed = true;
            }
            PackageVersion::Inherited(Some(actual)) => {
                issues.push(CargoIssue::VersionGroupInheritedMismatch {
                    actual: actual.to_string(),
                    expected: expected_string,
                });
            }
            _ => {}
        }
    }

    if matches!(modified_manifest.dependencies(crates), Some(d) if d.is_empty()) {
        issues.push(CargoIssue::PackageDependenciesEmpty);
        changed = true;
        modified_manifest.remove(cargo::DEPENDENCIES);
    }

    if matches!(modified_manifest.dev_dependencies(crates), Some(d) if d.is_empty()) {
        issues.push(CargoIssue::PackageDevDependenciesEmpty);
        changed = true;
        modified_manifest.remove(cargo::DEV_DEPENDENCIES);
    }

    if matches!(modified_manifest.build_dependencies(crates), Some(d) if d.is_empty()) {
        issues.push(CargoIssue::PackageBuildDependenciesEmpty);
        changed = true;
        modified_manifest.remove(cargo::BUILD_DEPENDENCIES);
    }

    {
        let mut package = modified_manifest.ensure_package_mut()?;
        let mut keys = Vec::new();

        for (key, _) in package.as_ref().table().iter() {
            if let Some(key) = cargo_key(key) {
                keys.push(key);
            }
        }

        let mut sorted_keys = keys.clone();
        sorted_keys.sort();

        if keys != sorted_keys {
            issues.push(CargoIssue::KeysNotSorted {
                actual: keys,
                expected: sorted_keys,
            });
            package.sort_package_keys()?;
            changed = true;
        }
    }

    Ok((issues, changed.then_some(modified_manifest)))
}

#[cfg(test)]
mod tests {
    use musli::storage::Encoding;

    use super::{CargoKey, cargo_toml_issues, update_documentation};
    use crate::cargo::{Manifest, RustVersion};
    use crate::changes::CargoIssue;
    use crate::model::UpdateParams;
    use crate::workspace::Crates;

    const DOCS_RS: &str = "https://docs.rs/foo";

    /// The issue found in a package with the given line, and the line after.
    fn documentation(
        line: &str,
        documentation: Option<&str>,
        replace_documentation: bool,
    ) -> (Option<String>, String) {
        let input = format!("[package]\nname = \"foo\"\n{line}");
        let mut manifest = Manifest::parse_for_test("Cargo.toml", &input).unwrap();

        let update = UpdateParams {
            license: None,
            readme: None,
            repository: None,
            documentation,
            replace_documentation,
            authors: Vec::new(),
        };

        let mut package = manifest.ensure_package_mut().unwrap();
        let issue = update_documentation(&mut package, &update).unwrap();
        let output = manifest.to_toml_string();
        let line = output.strip_prefix("[package]\nname = \"foo\"\n").unwrap();
        (
            issue.as_ref().map(CargoIssue::to_string),
            line.trim_end().to_owned(),
        )
    }

    #[test]
    fn existing_documentation_is_kept() {
        for line in [
            "documentation = \"https://example.com/manual/\"",
            "documentation = \"https://docs.rs/foo\"",
            "documentation.workspace = true",
            "documentation = { workspace = true }",
        ] {
            assert_eq!(
                documentation(line, Some(DOCS_RS), false),
                (None, line.to_owned())
            );
        }
    }

    #[test]
    fn missing_documentation_is_set() {
        let missing = Some("package.documentation: missing".to_owned());
        let expected = format!("documentation = \"{DOCS_RS}\"");

        for line in ["", "documentation = \"\""] {
            for replace in [false, true] {
                assert_eq!(
                    documentation(line, Some(DOCS_RS), replace),
                    (missing.clone(), expected.clone())
                );
            }

            assert_eq!(documentation(line, None, false), (None, line.to_owned()));
        }
    }

    #[test]
    fn existing_documentation_can_be_replaced() {
        assert_eq!(
            documentation(
                "documentation = \"https://example.com/manual/\"",
                Some(DOCS_RS),
                true
            ),
            (
                Some("package.documentation: wrong".to_owned()),
                format!("documentation = \"{DOCS_RS}\"")
            )
        );

        for line in [
            "documentation = \"https://docs.rs/foo\"",
            "documentation.workspace = true",
        ] {
            assert_eq!(
                documentation(line, Some(DOCS_RS), true),
                (None, line.to_owned())
            );
        }
    }

    /// Keys are part of staged changes, so their encoding must not change
    /// when keys are added or reordered.
    #[test]
    fn encoding_is_stable() {
        let keys = [
            CargoKey::Name,
            CargoKey::Version,
            CargoKey::Authors,
            CargoKey::Edition,
            CargoKey::RustVersion,
            CargoKey::Description,
            CargoKey::Documentation,
            CargoKey::Readme,
            CargoKey::Homepage,
            CargoKey::Repository,
            CargoKey::License,
            CargoKey::Keywords,
            CargoKey::Categories,
            CargoKey::Resolver,
            CargoKey::Publish,
        ];

        let encoding = Encoding::new();
        let bytes = encoding.to_vec(&keys).unwrap();
        assert_eq!(
            bytes,
            [15, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]
        );
        let decoded: Vec<CargoKey> = encoding.from_slice(&bytes).unwrap();
        assert_eq!(decoded, keys);
    }

    #[test]
    fn publish_sorts_between_categories_and_resolver() {
        assert!(CargoKey::Categories < CargoKey::Publish);
        assert!(CargoKey::Publish < CargoKey::Resolver);
    }

    /// Check a crate with the given `[package]` lines in a workspace with the
    /// given `[workspace.package]` lines, returning what is reported and the
    /// `[package]` lines if they are changed.
    fn check(workspace: &str, package: &str) -> (Vec<String>, Option<String>) {
        const HEAD: &str = "[package]\nname = \"foo\"\n";

        let root = format!("[workspace]\nmembers = [\"foo\"]\n\n[workspace.package]\n{workspace}");
        let root = Manifest::parse_for_test("Cargo.toml", &root).unwrap();
        let manifest = format!("{HEAD}{package}");
        let manifest = Manifest::parse_for_test("foo/Cargo.toml", &manifest).unwrap();
        let crates = Crates::from_manifests_for_test(vec![root, manifest.clone()]);

        let update = UpdateParams {
            license: Some("MIT"),
            readme: Some("README.md"),
            repository: Some("https://github.com/owner/foo"),
            documentation: None,
            replace_documentation: false,
            authors: vec!["Configured".to_owned()],
        };

        let (issues, fixed) = cargo_toml_issues(
            &crates,
            &manifest,
            &update,
            Some(RustVersion::new(1, 80)),
            None,
        )
        .unwrap();

        assert_eq!(
            fixed.is_some(),
            issues.iter().any(CargoIssue::is_fixable),
            "{package}"
        );

        let fixed = fixed.map(|manifest| {
            let output = manifest.to_toml_string();
            output.strip_prefix(HEAD).unwrap().to_owned()
        });

        (issues.iter().map(CargoIssue::to_string).collect(), fixed)
    }

    /// Valid values of every field which is checked, in the order of the keys.
    const FIELDS: [(&str, &str); 7] = [
        ("authors", "[\"Someone\"]"),
        ("description", "\"A crate.\""),
        ("readme", "\"README.md\""),
        ("repository", "\"https://github.com/owner/foo\""),
        ("license", "\"MIT\""),
        ("keywords", "[\"a\", \"b\"]"),
        ("categories", "[\"a\", \"b\"]"),
    ];

    /// Every field as inherited by the crate, and as set in the workspace,
    /// with the value of `field` replaced, or left out if it is `None`.
    fn inherited(field: &str, value: Option<&str>) -> (String, String) {
        let mut workspace = String::new();
        let mut package = String::new();

        for (name, valid) in FIELDS {
            let value = if name == field { value } else { Some(valid) };

            if let Some(value) = value {
                workspace.push_str(&format!("{name} = {value}\n"));
            }

            package.push_str(&format!("{name}.workspace = true\n"));
        }

        (workspace, package)
    }

    #[test]
    fn inherited_fields_are_valid() {
        let (workspace, package) = inherited("", None);
        assert_eq!(check(&workspace, &package), (Vec::new(), None));

        let package = package.replace(".workspace = true", " = { workspace = true }");
        assert_eq!(check(&workspace, &package), (Vec::new(), None));
    }

    #[test]
    fn inherited_fields_are_only_reported() {
        for (field, value, expected) in [
            ("license", None, "package.license: missing"),
            ("license", Some("\"Apache-2.0\""), "package.license: wrong"),
            ("readme", None, "package.readme: missing"),
            ("readme", Some("\"OTHER.md\""), "package.readme: wrong"),
            ("repository", None, "package.repository: missing"),
            (
                "repository",
                Some("\"https://example.com\""),
                "package.repository: wrong",
            ),
            ("description", None, "package.description: missing"),
            ("description", Some("\"\""), "package.description: missing"),
            ("keywords", None, "package.keywords: missing"),
            ("keywords", Some("[]"), "package.keywords: missing"),
            (
                "keywords",
                Some("[\"b\", \"a\"]"),
                "package.keywords: not sorted",
            ),
            ("categories", None, "package.categories: missing"),
            ("categories", Some("[]"), "package.categories: missing"),
            (
                "categories",
                Some("[\"b\", \"a\"]"),
                "package.categories: not sorted",
            ),
            ("authors", None, "authors: empty"),
            ("authors", Some("[]"), "authors: empty"),
        ] {
            let (workspace, package) = inherited(field, value);

            assert_eq!(
                check(&workspace, &package),
                (vec![format!("{expected} in `[workspace.package]`")], None),
                "{field} = {value:?}"
            );
        }
    }

    #[test]
    fn redundant_inherited_homepage_is_only_reported() {
        let (mut workspace, package) = inherited("", None);
        workspace.push_str("homepage = \"https://github.com/owner/foo/\"\n");

        let inherited = package.replace(
            "repository.workspace",
            "homepage.workspace = true\nrepository.workspace",
        );
        let expected = "package.homepage: redundant with package.repository";
        assert_eq!(
            check(&workspace, &inherited),
            (vec![format!("{expected} in `[workspace.package]`")], None)
        );

        // One of the crate itself is removed.
        let own = package.replace(
            "repository.workspace",
            "homepage = \"https://github.com/owner/foo\"\nrepository.workspace",
        );
        assert_eq!(
            check(&workspace, &own),
            (vec![expected.to_owned()], Some(package))
        );
    }

    /// Fixing fields of the crate itself leaves those which are inherited.
    #[test]
    fn inherited_fields_are_kept_by_fixes() {
        let (workspace, package) = inherited("authors", Some("[]"));
        let (issues, fixed) = check(
            &workspace,
            &package.replace("license.workspace = true", "license = \"Apache-2.0\""),
        );
        assert_eq!(
            issues,
            [
                "package.license: wrong",
                "authors: empty in `[workspace.package]`"
            ]
        );
        assert_eq!(
            fixed.unwrap(),
            package.replace("license.workspace = true", "license = \"MIT\"")
        );
    }

    #[test]
    fn inherited_version_of_unpublished_crate_is_kept() {
        let version = "version = \"0.1.0\"\n";
        let publish = "publish = false\n";

        let package = format!("version.workspace = true\n{publish}");
        assert_eq!(check(version, &package), (Vec::new(), None));

        let (issues, fixed) = check(version, &format!("{version}{publish}"));
        assert_eq!(issues.len(), 1);
        assert_eq!(fixed.as_deref(), Some(publish));
    }
}
