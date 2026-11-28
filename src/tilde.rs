//! Showing paths to the user with the home directory abbreviated to `~`.
//!
//! This is only for output a person reads: messages, logs, errors and
//! reports. Paths written to files or passed to other programs must stay as
//! they are.

use std::borrow::Cow;
use std::fmt;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::OnceLock;

/// The home directory paths are abbreviated against, set once at startup.
static HOME: OnceLock<PathBuf> = OnceLock::new();

/// Set the home directory which displayed paths are abbreviated against.
///
/// Only the first call has an effect. Until it is called, paths are shown
/// unabbreviated.
pub(crate) fn set_home(home: &Path) {
    _ = HOME.set(home.to_owned());
}

/// Extension trait to display a path with the home directory abbreviated to
/// `~`.
pub(crate) trait Tilde {
    /// Display the path with the home directory abbreviated to `~`.
    fn tilde(&self) -> Display<'_>;
}

impl<P> Tilde for P
where
    P: ?Sized + AsRef<Path>,
{
    #[inline]
    fn tilde(&self) -> Display<'_> {
        Display {
            home: HOME.get().map(PathBuf::as_path),
            path: self.as_ref(),
        }
    }
}

/// Abbreviate `value` to start with `~` if it is a path inside of the home
/// directory, otherwise return it as-is.
pub(crate) fn abbreviate_str(value: &str) -> Cow<'_, str> {
    let display = value.tilde();

    if display.is_abbreviated() {
        Cow::Owned(display.to_string())
    } else {
        Cow::Borrowed(value)
    }
}

/// A path displayed with the home directory abbreviated to `~`, as made by
/// [`Tilde::tilde`].
pub(crate) struct Display<'a> {
    home: Option<&'a Path>,
    path: &'a Path,
}

impl<'a> Display<'a> {
    /// Test if the path is shown abbreviated.
    fn is_abbreviated(&self) -> bool {
        self.rest().is_some()
    }

    /// The path relative to the home directory, if it is inside of it.
    fn rest(&self) -> Option<&'a Path> {
        // NB: Only an absolute home directory is used, so that a relative
        // path is never mistaken for being inside of it, and `strip_prefix`
        // compares whole components so `/home/mex` is not inside `/home/me`.
        let home = self.home.filter(|home| home.is_absolute())?;
        self.path.strip_prefix(home).ok()
    }

    /// Display `path` abbreviated against `home`.
    #[cfg(test)]
    fn with_home(home: Option<&'a Path>, path: &'a Path) -> Self {
        Self { home, path }
    }
}

impl fmt::Display for Display<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.rest() {
            Some(rest) if rest.as_os_str().is_empty() => f.write_str("~"),
            Some(rest) => write!(f, "~{MAIN_SEPARATOR}{}", rest.display()),
            None => self.path.display().fmt(f),
        }
    }
}

impl fmt::Debug for Display<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{MAIN_SEPARATOR, Path, PathBuf};

    use super::Display;

    fn show(home: Option<&str>, path: &str) -> String {
        Display::with_home(home.map(Path::new), Path::new(path)).to_string()
    }

    fn abs(parts: &[&str]) -> String {
        let mut p = PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" });
        p.extend(parts);
        p.display().to_string()
    }

    #[test]
    fn abbreviates_home() {
        let home = abs(&["home", "me"]);
        let home = Some(home.as_str());
        let s = MAIN_SEPARATOR;

        assert_eq!(show(home, &abs(&["home", "me"])), "~");
        assert_eq!(show(home, &abs(&["home", "me", "a"])), format!("~{s}a"));
        assert_eq!(
            show(home, &abs(&["home", "me", "a", "b.toml"])),
            format!("~{s}a{s}b.toml")
        );
    }

    #[test]
    fn leaves_other_paths() {
        let home = abs(&["home", "me"]);
        let home = Some(home.as_str());

        for path in [
            abs(&["home", "mex"]),
            abs(&["home", "mex", "a"]),
            abs(&["home"]),
            abs(&["etc", "kick"]),
            String::from("home/me/a"),
            String::from("relative"),
            String::new(),
        ] {
            assert_eq!(show(home, &path), path);
        }
    }

    #[test]
    fn no_home() {
        let path = abs(&["home", "me", "a"]);
        assert_eq!(show(None, &path), path);
        // A relative home is never used.
        assert_eq!(show(Some("me"), "me/a"), "me/a");
    }
}
