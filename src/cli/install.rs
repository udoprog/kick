use clap::Parser;

use crate::cli::WithRepos;
use crate::cli::deploy::{self, Common, Planned};
use crate::config::Section;
use crate::error::Result;
use crate::terminal;

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    #[command(flatten)]
    pub(crate) common: Common,
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    // NB: An install is a deployment to the machine kick is running on, which
    // is configured through the `[install]` section instead.
    let opts = deploy::Opts::local(opts.common.clone());

    with_repos.run(
        "install",
        format_args!("install: {opts:?}"),
        |scope, cx, repo| {
            let planned = Planned::new(scope, cx, &opts, repo, Section::Install)?;
            let mut buf = terminal::stdout_buffer();
            let result = deploy::deploy(scope, &mut buf, cx, &opts, repo, &planned);
            terminal::write_output(scope, buf.as_slice(), &[]);
            result
        },
    )?;

    Ok(())
}
