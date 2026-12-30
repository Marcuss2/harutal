//! Minimal command-line parsing for the `harutald` daemon binary.

/// Parsed `harutald` command-line arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HarutaldCliArgs {
    /// Disable the Linux system tray icon even when `daemon.tray_icon = true`.
    pub no_tray: bool,
    /// Print command help and exit.
    pub help: bool,
    /// Print the daemon build version and exit.
    pub version: bool,
}

impl HarutaldCliArgs {
    /// Parses arguments after the program name.
    ///
    /// # Errors
    ///
    /// Returns a concise message for any unknown argument.
    pub fn parse<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut parsed = Self::default();
        for arg in args {
            match arg.as_str() {
                "--no-tray" => parsed.no_tray = true,
                "--help" | "-h" => parsed.help = true,
                "--version" | "-V" => parsed.version = true,
                other => {
                    return Err(format!(
                        "unknown argument `{other}`; supported flags: --no-tray, --help, --version"
                    ));
                }
            }
        }
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<HarutaldCliArgs, String> {
        HarutaldCliArgs::parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn parses_no_tray_and_help_flags() {
        assert_eq!(parse(&[]).unwrap(), HarutaldCliArgs::default());
        let args = parse(&["--no-tray"]).unwrap();
        assert!(args.no_tray);
        assert!(!args.help);
        assert!(!args.version);
        let help = parse(&["--help"]).unwrap();
        assert!(help.help);
        let version = parse(&["--version"]).unwrap();
        assert!(version.version);
    }

    #[test]
    fn rejects_unknown_arguments() {
        let error = parse(&["--bogus"]).unwrap_err();
        assert!(error.contains("--bogus"));
    }
}
