//! Shell integration: decide how to launch the user's shell so it emits OSC 133 prompt marks.
//! The scripts are embedded in the binary and written to a cache dir at startup. Your own rc
//! files are never modified: zsh starts via a wrapper ZDOTDIR and bash via --rcfile, and both
//! source your real config first. Set MTERM_NO_INTEGRATION=1 to launch the plain login shell.
use std::path::{Path, PathBuf};

const ZSH_FILES: [(&str, &str); 4] = [
    (".zshenv", include_str!("../shell/zsh/.zshenv")),
    (".zprofile", include_str!("../shell/zsh/.zprofile")),
    (".zshrc", include_str!("../shell/zsh/.zshrc")),
    ("mterm-integration.zsh", include_str!("../shell/zsh/mterm-integration.zsh")),
];
const BASH_FILES: [(&str, &str); 2] = [
    ("mterm.bashrc", include_str!("../shell/bash/mterm.bashrc")),
    ("mterm-integration.bash", include_str!("../shell/bash/mterm-integration.bash")),
];

/// How to start a shell: program path, full argv (argv[0] first) and extra environment.
pub struct Plan {
    pub program: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Which integration was applied ("zsh", "bash") or None for a plain login shell.
    #[cfg_attr(not(test), allow(dead_code))]
    pub integration: Option<&'static str>,
}

pub fn default_cache_root() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    home.join("Library/Caches/mterm/shell-integration")
}

fn write_if_changed(path: &Path, contents: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|c| c == contents) { return Ok(()); }
    std::fs::write(path, contents)
}

fn install(dir: &Path, files: &[(&str, &str)]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, body) in files { write_if_changed(&dir.join(name), body)?; }
    Ok(())
}

/// Plan for `shell` (a path such as /bin/zsh). Falls back to a plain login shell on any problem.
pub fn plan_for(shell: &str, cache_root: &Path) -> Plan {
    let base = shell.rsplit('/').next().unwrap_or("sh").to_string();
    let plain = || Plan {
        program: shell.to_string(), argv: vec![format!("-{base}")],
        env: vec![], integration: None,
    };
    if std::env::var_os("MTERM_NO_INTEGRATION").is_some() { return plain(); }
    let mut env = vec![("TERM_PROGRAM".to_string(), "mterm".to_string())];
    match base.as_str() {
        "zsh" => {
            let dir = cache_root.join("zsh");
            if install(&dir, &ZSH_FILES).is_err() { return plain(); }
            env.push(("ZDOTDIR".into(), dir.to_string_lossy().into_owned()));
            // Remember the user's own ZDOTDIR (if any) so the wrapper can chain to it.
            if let Some(orig) = std::env::var_os("ZDOTDIR") {
                env.push(("MTERM_ORIG_ZDOTDIR".into(), orig.to_string_lossy().into_owned()));
            }
            Plan { program: shell.into(), argv: vec!["-zsh".into()], env, integration: Some("zsh") }
        }
        "bash" => {
            let dir = cache_root.join("bash");
            if install(&dir, &BASH_FILES).is_err() { return plain(); }
            let rc = dir.join("mterm.bashrc").to_string_lossy().into_owned();
            Plan { program: shell.into(), argv: vec!["bash".into(), "--rcfile".into(), rc], env, integration: Some("bash") }
        }
        _ => plain(),
    }
}

/// Plan for the user's $SHELL.
pub fn plan_default() -> Plan {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    plan_for(&shell, &default_cache_root())
}
