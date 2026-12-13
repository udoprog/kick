use crate::config::{Distribution, Os};
use crate::error::{Message, Result};

use super::SessionConfig;

/// A run on configuration.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum RunOn {
    /// Run on the same system (default).
    #[default]
    Same,
    /// Run over WSL with the specified distribution.
    Wsl(Distribution),
}

impl RunOn {
    /// Construct a [`RunOn`] from the specified system.
    pub(super) fn from_os(
        batch: &SessionConfig<'_, '_>,
        os: &Os,
        dist: Distribution,
    ) -> Result<RunOn> {
        if batch.cx.os == *os {
            return Ok(RunOn::Same);
        }

        if batch.cx.os == Os::Windows && *os == Os::Linux && !batch.cx.system.wsl.is_empty() {
            return Ok(RunOn::Wsl(dist));
        }

        Err(Message::UnsupportedPlatform {
            target_os: os.to_string(),
            target_dist: dist.to_string(),
            current_os: batch.cx.os.to_string(),
            current_dist: batch.cx.dist.to_string(),
        }
        .into())
    }
}
