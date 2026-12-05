mod config;
mod glyph;
mod gpu;
mod integration;
mod pty;
mod term;
mod view;

/// "0.2.0 (build 57)": the Cargo version, plus the commit count when built with bundle.sh.
fn version_string() -> String {
    match option_env!("MTERM_BUILD") {
        Some(b) => format!("{} (build {b})", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// Parsed command line (`.workflow/spec.md` §5.4).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cli {
    pub version: bool,
    pub profile: Option<String>,
}

/// `args` excludes the program name. `--version` / `-V` anywhere wins; `--profile <name>` and
/// `--profile=<name>` pick a profile (the last one wins); anything else (macOS adds `-psn_...`) is ignored.
pub(crate) fn parse_cli<I: IntoIterator<Item = String>>(args: I) -> Result<Cli, String> {
    const NEEDS_NAME: &str = "--profile requires a profile name";
    let args: Vec<String> = args.into_iter().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        return Ok(Cli { version: true, profile: None });
    }
    let mut profile = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let val = if arg == "--profile" {
            it.next().unwrap_or_default()
        } else if let Some(v) = arg.strip_prefix("--profile=") {
            v.to_string()
        } else {
            continue;
        };
        if val.trim().is_empty() { return Err(NEEDS_NAME.into()); }
        profile = Some(val);
    }
    Ok(Cli { version: false, profile })
}

fn main() {
    match parse_cli(std::env::args().skip(1)) {
        Err(msg) => {
            eprintln!("mterm: {msg}");
            std::process::exit(2);
        }
        Ok(Cli { version: true, .. }) => println!("mTerm {}", version_string()),
        Ok(Cli { version: false, profile }) => view::run(profile),
    }
}

/// Phase 2 (RED) tests for the `--profile` command line (`.workflow/spec.md` §5.4, §8.4).
#[cfg(test)]
mod profile_tests {
    use super::*;

    fn cli(args: &[&str]) -> Result<Cli, String> { parse_cli(args.iter().map(|s| s.to_string())) }
    fn ok(version: bool, profile: Option<&str>) -> Result<Cli, String> {
        Ok(Cli { version, profile: profile.map(String::from) })
    }
    const NEEDS_NAME: &str = "--profile requires a profile name";

    #[test]
    fn parse_cli_args() {
        // --- Nothing to do.
        assert_eq!(cli(&[]), ok(false, None));

        // --- Version wins over everything, wherever it appears.
        assert_eq!(cli(&["--version"]), ok(true, None));
        assert_eq!(cli(&["-V"]), ok(true, None));
        assert_eq!(cli(&["--profile", "--version"]), ok(true, None), "the flag is the value of nothing: print the version");
        assert_eq!(cli(&["--profile", "a", "--version"]), ok(true, None));
        assert_eq!(cli(&["--version", "--profile", "a"]), ok(true, None));
        assert_eq!(cli(&["--profile=a", "-V"]), ok(true, None));
        assert_eq!(cli(&["--profile", "-V"]), ok(true, None));
        assert_eq!(cli(&["--profile", "   ", "--version"]), ok(true, None), "version is checked before the profile is validated");
        assert_eq!(cli(&["--profile=", "--version"]), ok(true, None));

        // --- Profile, both spellings.
        assert_eq!(cli(&["--profile", "mterm"]), ok(false, Some("mterm")));
        assert_eq!(cli(&["--profile=mterm"]), ok(false, Some("mterm")));
        assert_eq!(cli(&["--profile", "mTerm"]), ok(false, Some("mTerm")), "casing is preserved; lookup is case-insensitive later");
        assert_eq!(cli(&["--profile=My Proj"]), ok(false, Some("My Proj")));
        assert_eq!(cli(&["--profile", "日本語"]), ok(false, Some("日本語")));
        assert_eq!(cli(&["--profile=a=b"]), ok(false, Some("a=b")), "only the first `=` splits");

        // --- Repeated: the last one wins, in any mix of spellings.
        assert_eq!(cli(&["--profile", "a", "--profile", "b"]), ok(false, Some("b")));
        assert_eq!(cli(&["--profile=a", "--profile=b"]), ok(false, Some("b")));
        assert_eq!(cli(&["--profile", "a", "--profile=b"]), ok(false, Some("b")));
        assert_eq!(cli(&["--profile=a", "--profile", "b"]), ok(false, Some("b")));

        // --- Missing, empty or blank values are errors with the documented message.
        assert_eq!(cli(&["--profile"]), Err(NEEDS_NAME.to_string()));
        assert_eq!(cli(&["--profile", "   "]), Err(NEEDS_NAME.to_string()));
        assert_eq!(cli(&["--profile", ""]), Err(NEEDS_NAME.to_string()));
        assert_eq!(cli(&["--profile="]), Err(NEEDS_NAME.to_string()));
        assert_eq!(cli(&["--profile=   "]), Err(NEEDS_NAME.to_string()));
        assert_eq!(cli(&["--profile", "a", "--profile"]), Err(NEEDS_NAME.to_string()), "a later bad flag is still an error");
        assert_eq!(cli(&["--profile", "a", "--profile="]), Err(NEEDS_NAME.to_string()));
        assert!(cli(&["x", "--profile"]).is_err());

        // --- Unknown arguments (macOS launch services adds some) are ignored.
        assert_eq!(cli(&["-psn_0_12345"]), ok(false, None));
        assert_eq!(cli(&["-psn_0_12345", "-NSDocumentRevisionsDebugMode", "YES", "--profile", "api"]), ok(false, Some("api")));
        assert_eq!(cli(&["foo", "--profile=a", "bar", "-x", "--unknown=1"]), ok(false, Some("a")));
        assert_eq!(cli(&["--profilex=a"]), ok(false, None), "not our flag");
        assert_eq!(cli(&["--profilemterm", "x"]), ok(false, None));
        assert_eq!(cli(&["-profile", "x"]), ok(false, None), "single dash is not `--profile`");
        assert_eq!(cli(&["--Profile", "x"]), ok(false, None), "flags are case-sensitive");
        assert_eq!(cli(&["--versions"]), ok(false, None));
        assert_eq!(cli(&["-v"]), ok(false, None));
        assert_eq!(cli(&["-psn_0_1", "--version"]), ok(true, None));
    }
}
