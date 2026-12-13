use std::fmt;

use crate::error::Result;
use musli::{Decode, Encode};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::cargo::rust_version::NO_PUBLISH_VERSION_OMIT;
use crate::cargo::{self, Manifest, RustVersion};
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

/// Validate the main `Cargo.toml`.
#[allow(clippy::collapsible_else_if, clippy::collapsible_if)]
pub(crate) fn work_cargo_toml(
    cx: &Ctxt<'_>,
    crates: &Crates,
    manifest: &Manifest,
    update: &UpdateParams<'_>,
    rust_version: Option<RustVersion>,
    group_version: Option<&Version>,
) -> Result<()> {
    let mut modified_manifest = manifest.clone();
    let mut package = modified_manifest.ensure_package_mut()?;
    let mut issues = Vec::new();
    let mut changed = false;

    macro_rules! check {
        ($get:ident, $insert:ident, $missing:ident, $wrong:ident) => {
            match (package.as_ref().$get(), &update.$get) {
                (None, Some(update)) => {
                    package.$insert(update.clone())?;
                    issues.push(CargoIssue::$missing);
                    changed = true;
                }
                (Some(value), Some(update)) if value != *update => {
                    package.$insert(update.clone())?;
                    issues.push(CargoIssue::$wrong);
                    changed = true;
                }
                _ => {}
            }
        };
    }

    if package.as_ref().is_publish() {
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
        if let (Some(homepage), Some(repository)) =
            (package.as_ref().homepage(), package.as_ref().repository())
        {
            if homepage.trim_end_matches('/') == repository.trim_end_matches('/') {
                package.remove_homepage();
                issues.push(CargoIssue::RedundantPackageHomepage);
                changed = true;
            }
        }

        check! {
            documentation,
            insert_documentation,
            MissingPackageDocumentation,
            WrongPackageDocumentation
        };

        if package
            .as_ref()
            .description()
            .filter(|d| !d.is_empty())
            .is_none()
        {
            issues.push(CargoIssue::PackageDescription);
        }

        if package
            .as_ref()
            .categories()
            .filter(|value| !value.is_empty())
            .is_none()
        {
            issues.push(CargoIssue::PackageCategories);
        }

        if package
            .as_ref()
            .keywords()
            .filter(|value| !value.is_empty())
            .is_none()
        {
            issues.push(CargoIssue::PackageKeywords);
        }

        if package
            .as_ref()
            .authors()
            .filter(|authors| !authors.is_empty())
            .is_none()
        {
            issues.push(CargoIssue::PackageAuthorsEmpty);
            changed = true;
            package.insert_authors(update.authors.to_vec())?;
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

        if let Some(categories) = package.as_ref().categories() {
            let categories = categories
                .iter()
                .flat_map(|v| Some(v.as_str()?.to_owned()))
                .collect::<Vec<_>>();
            let mut sorted = categories.clone();
            sorted.sort();

            if categories != sorted {
                issues.push(CargoIssue::PackageCategoriesNotSorted);
                changed = true;
                package.insert_categories(sorted)?;
            }
        }

        if let Some(keywords) = package.as_ref().keywords() {
            let keywords = keywords
                .iter()
                .flat_map(|v| Some(v.as_str()?.to_owned()))
                .collect::<Vec<_>>();
            let mut sorted = keywords.clone();
            sorted.sort();

            if keywords != sorted {
                issues.push(CargoIssue::PackageKeywordsNotSorted);
                changed = true;
                package.insert_keywords(sorted)?;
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

    if !issues.is_empty() {
        cx.change(Change::CargoTomlIssues {
            path: manifest.path().to_owned(),
            cargo: changed.then_some(modified_manifest),
            issues,
        })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use musli::storage::Encoding;

    use super::CargoKey;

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
}
