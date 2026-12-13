use termcolor::{Color, ColorSpec};

/// System colors.
pub(crate) struct Colors {
    pub(crate) title: ColorSpec,
    pub(crate) matrix: ColorSpec,
    pub(crate) red: ColorSpec,
    pub(crate) green: ColorSpec,
    pub(crate) dim: ColorSpec,
    pub(crate) accent: ColorSpec,
    pub(crate) muted: ColorSpec,
}

impl Colors {
    /// Construct colors system.
    pub(crate) fn new() -> Self {
        let mut title = ColorSpec::new();
        title.set_bold(true);

        let mut matrix = ColorSpec::new();
        matrix.set_fg(Some(Color::Yellow));

        let mut red = ColorSpec::new();
        red.set_fg(Some(Color::Red));

        let mut green = ColorSpec::new();
        green.set_fg(Some(Color::Green));

        let dim = ColorSpec::new();

        let mut accent = ColorSpec::new();
        accent.set_fg(Some(Color::Cyan)).set_bold(true);

        let mut muted = ColorSpec::new();
        muted.set_dimmed(true);

        Self {
            title,
            matrix,
            red,
            green,
            dim,
            accent,
            muted,
        }
    }
}
