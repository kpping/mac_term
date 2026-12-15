//! Shell integration: decide how to launch the user's shell so it emits OSC 133 prompt marks.
//! The scripts are embedded in the binary and written to the Application Support dir at startup. Your own rc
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

/// Integration root: `~/Library/Application Support/mterm/shell-integration`, or under the
/// temp dir when HOME is unknown.
pub fn integration_root_for(home: Option<&Path>) -> PathBuf {
    match home {
        Some(h) => h.join("Library/Application Support/mterm/shell-integration"),
        None => std::env::temp_dir().join("mterm/shell-integration"),
    }
}

pub fn default_integration_root() -> PathBuf {
    integration_root_for(std::env::var_os("HOME").as_deref().map(Path::new))
}

/// Atomic write: unique temp file in the same directory, then rename over the target.
fn write_if_changed(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if std::fs::read_to_string(path).is_ok_and(|c| c == contents) { return Ok(()); }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = parent.join(format!(
        ".{name}.{}.{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let res = std::fs::write(&tmp, contents).and_then(|_| std::fs::rename(&tmp, path));
    if res.is_err() { let _ = std::fs::remove_file(&tmp); }
    res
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
    plan_for(&shell, &default_integration_root())
}

/// Result of `install_zsh_integration`.
#[derive(Debug, PartialEq)]
pub enum ZshInstallOutcome { Installed(PathBuf), AlreadyInstalled(PathBuf) }

/// `d` if it is non-empty and not the mTerm wrapper dir.
fn usable<'a>(d: Option<&'a Path>, wrapper_dir: &Path) -> Option<&'a Path> {
    d.filter(|d| !d.as_os_str().is_empty() && *d != wrapper_dir)
}

/// Target `.zshrc` for the given environment (None when HOME is missing or empty).
pub fn zshrc_path_for(home: Option<&Path>, zdotdir: Option<&Path>, orig_zdotdir: Option<&Path>, integration_root: &Path) -> Option<PathBuf> {
    let home = home.filter(|h| !h.as_os_str().is_empty())?;
    let wrapper = integration_root.join("zsh");
    let dir = usable(zdotdir, &wrapper).or_else(|| usable(orig_zdotdir, &wrapper)).unwrap_or(home);
    Some(dir.join(".zshrc"))
}

/// Parse the output of the zsh ZDOTDIR probe: last non-empty line, absolute paths only.
pub fn parse_zsh_dir_probe(stdout: &str) -> Option<PathBuf> {
    let line = stdout.lines().map(|l| l.trim_end_matches('\r')).rfind(|l| !l.is_empty())?;
    line.starts_with('/').then(|| PathBuf::from(line))
}

/// ZDOTDIR to set in the probe's child env: the process ZDOTDIR if usable, else usable
/// MTERM_ORIG_ZDOTDIR, else None (= unset).
pub fn probe_zdotdir_env(zdotdir: Option<&Path>, orig_zdotdir: Option<&Path>, integration_root: &Path) -> Option<PathBuf> {
    let wrapper = integration_root.join("zsh");
    usable(zdotdir, &wrapper).or_else(|| usable(orig_zdotdir, &wrapper)).map(Path::to_path_buf)
}

/// `resolve_user_zshrc` with the environment and the probe injected. `probe` returns the child's
/// stdout iff it exited 0 in time (None on timeout, spawn error or non-zero exit).
pub fn resolve_user_zshrc_with(
    home: Option<&Path>, env_zdotdir: Option<&Path>, env_orig_zdotdir: Option<&Path>,
    integration_root: &Path, probe: impl FnOnce() -> Option<String>,
) -> Option<PathBuf> {
    match probe().and_then(|s| parse_zsh_dir_probe(&s)) {
        Some(dir) => zshrc_path_for(home, Some(&dir), None, integration_root),
        None => zshrc_path_for(home, env_zdotdir, env_orig_zdotdir, integration_root),
    }
}

/// Bounded reap after `kill`: never block in `wait()` (it can hang when SIGCHLD is ignored).
fn reap_killed(child: &mut std::process::Child) {
    for _ in 0..10 {
        if !matches!(child.try_wait(), Ok(None)) { break; }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Run the zsh probe; stdout iff it exited 0 within ~2 s.
fn run_zsh_probe(zdotdir: Option<&Path>) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("/bin/zsh");
    cmd.args(["-c", "print -r -- \"${ZDOTDIR:-$HOME}\""])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .env_remove("MTERM_ORIG_ZDOTDIR");
    match zdotdir { Some(d) => { cmd.env("ZDOTDIR", d); } None => { cmd.env_remove("ZDOTDIR"); } }
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    // Drain on a helper thread (stdout EOF = done) so a chatty rc file can never stall the child.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let Ok(stdout) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) else {
        if matches!(child.try_wait(), Ok(None)) { let _ = child.kill(); reap_killed(&mut child); }
        return None;
    };
    // EOF seen: collect the exit status briefly. With SIGCHLD ignored the child is auto-reaped and
    // try_wait fails with ECHILD; the status is then unknowable, so trust the output.
    let poll_until = deadline.max(std::time::Instant::now() + std::time::Duration::from_millis(50));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then_some(stdout),
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => return Some(stdout),
            Ok(None) if std::time::Instant::now() < poll_until => std::thread::sleep(std::time::Duration::from_millis(5)),
            _ => {
                if matches!(child.try_wait(), Ok(None)) { let _ = child.kill(); reap_killed(&mut child); }
                return None;
            }
        }
    }
}

/// Ask the user's zsh where its `.zshrc` lives.
pub fn resolve_user_zshrc(integration_root: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let zdotdir = std::env::var_os("ZDOTDIR").map(PathBuf::from);
    let orig = std::env::var_os("MTERM_ORIG_ZDOTDIR").map(PathBuf::from);
    let child_zdotdir = probe_zdotdir_env(zdotdir.as_deref(), orig.as_deref(), integration_root);
    resolve_user_zshrc_with(
        home.as_deref(), zdotdir.as_deref(), orig.as_deref(), integration_root,
        || run_zsh_probe(child_zdotdir.as_deref()),
    )
}

/// Follow a symlink chain to its final referent (which may not exist).
fn resolve_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    let mut cur = path.to_path_buf();
    for hop in 0..=40 {
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                if hop == 40 { break; }
                let link = std::fs::read_link(&cur)?;
                cur = if link.is_absolute() { link } else {
                    cur.parent().unwrap_or_else(|| Path::new(".")).join(link)
                };
            }
            _ => return Ok(cur),
        }
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

const ZSH_SNIPPET: &str = "# mTerm shell integration\n\
[[ -r \"$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh\" ]] && \\\n\
\x20 source \"$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh\"\n";

/// Install the zsh integration files and append the source snippet to `zshrc` (idempotent).
pub fn install_zsh_integration(integration_root: &Path, zshrc: &Path) -> std::io::Result<ZshInstallOutcome> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    install(&integration_root.join("zsh"), &ZSH_FILES)?;
    let target = match std::fs::symlink_metadata(zshrc) {
        Ok(m) if m.file_type().is_symlink() => resolve_symlinks(zshrc)?,
        _ => zshrc.to_path_buf(),
    };
    let mut bytes = Vec::new();
    let mut mode = None;
    if target.exists() {
        bytes = std::fs::read(&target)?;
        mode = Some(std::fs::metadata(&target)?.permissions());
        let text = String::from_utf8_lossy(&bytes);
        if text.lines().any(|l| !l.trim().starts_with('#') && l.contains("mterm-integration.zsh")) {
            return Ok(ZshInstallOutcome::AlreadyInstalled(zshrc.to_path_buf()));
        }
    }
    if !bytes.is_empty() {
        if !bytes.ends_with(b"\n") { bytes.push(b'\n'); }
        if !bytes.ends_with(b"\n\n") { bytes.push(b'\n'); }
    }
    bytes.extend_from_slice(ZSH_SNIPPET.as_bytes());
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&parent)?;
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let res = (|| {
        std::fs::write(&tmp, &bytes)?;
        if let Some(p) = mode { std::fs::set_permissions(&tmp, p)?; }
        std::fs::rename(&tmp, &target)
    })();
    if let Err(e) = res { let _ = std::fs::remove_file(&tmp); return Err(e); }
    Ok(ZshInstallOutcome::Installed(zshrc.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integration_root_uses_application_support_when_home_is_set() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            integration_root_for(Some(home)),
            PathBuf::from("/Users/someone/Library/Application Support/mterm/shell-integration")
        );
    }

    #[test]
    fn integration_root_falls_back_to_temp_dir_without_home() {
        assert_eq!(integration_root_for(None), std::env::temp_dir().join("mterm/shell-integration"));
    }

    #[test]
    fn plan_default_uses_application_support_not_caches() {
        let root = default_integration_root();
        assert_eq!(root, integration_root_for(std::env::var_os("HOME").as_deref().map(Path::new)));
        assert!(root.ends_with("Library/Application Support/mterm/shell-integration"), "{root:?}");
    }

    #[test]
    fn write_if_changed_is_atomic_and_leaves_no_stray_temp_files() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("mterm-test-{}-wic", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("script.zsh");
        write_if_changed(&f, "one").unwrap();
        let ino1 = std::fs::metadata(&f).unwrap().ino();
        write_if_changed(&f, "one").unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().ino(), ino1, "unchanged body must not be rewritten");
        write_if_changed(&f, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "two");
        assert_ne!(std::fs::metadata(&f).unwrap().ino(), ino1, "changed body must be written to a temp file and renamed over the path");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("script.zsh")], "stray files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readme_tmux_section_documents_manual_sourcing() {
        let readme = include_str!("../README.md");
        let start = readme.find("\n## tmux").expect("README has a `## tmux` section");
        let rest = &readme[start + 1..];
        let end = rest[3..].find("\n## ").map_or(rest.len(), |i| i + 3);
        let sec = &rest[..end];
        let path = "$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh";
        let wants = [
            format!("[[ -r \"{path}\" ]]"),
            format!("source \"{path}\""),
            "$ZDOTDIR/.zshrc".to_string(),
            "~/.zshrc".to_string(),
            "unconditionally".to_string(),
            "MTERM_NO_CODEPOINT_BACKSPACE=1".to_string(),
        ];
        for want in &wants {
            assert!(sec.contains(want.as_str()), "README `## tmux` section must contain {want:?}");
        }
    }

    // ---- zsh install menu (AC-1..AC-4) ----
    const BLOCK: &str = "# mTerm shell integration\n[[ -r \"$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh\" ]] && \\\n  source \"$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh\"\n";

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mterm-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn inode(p: &Path) -> u64 { use std::os::unix::fs::MetadataExt; std::fs::metadata(p).unwrap().ino() }

    fn corrupt_zsh_files(root: &Path) {
        std::fs::create_dir_all(root.join("zsh")).unwrap();
        for (name, _) in ZSH_FILES { std::fs::write(root.join("zsh").join(name), "corrupt").unwrap(); }
    }

    fn assert_zsh_files_installed(root: &Path) {
        for (name, body) in ZSH_FILES {
            assert_eq!(std::fs::read_to_string(root.join("zsh").join(name)).unwrap(), body, "{name}");
        }
    }

    #[test]
    fn zshrc_path_requires_non_empty_home() {
        let root = Path::new("/r/shell-integration");
        assert_eq!(zshrc_path_for(None, None, None, root), None);
        assert_eq!(zshrc_path_for(Some(Path::new("")), Some(Path::new("/z")), None, root), None);
    }

    #[test]
    fn zshrc_path_prefers_usable_zdotdir_then_orig_then_home() {
        let root = Path::new("/r/shell-integration");
        let home = Path::new("/Users/u");
        let wrapper = root.join("zsh");
        assert_eq!(zshrc_path_for(Some(home), Some(Path::new("/z")), Some(Path::new("/o")), root), Some(PathBuf::from("/z/.zshrc")));
        assert_eq!(zshrc_path_for(Some(home), Some(&wrapper), Some(Path::new("/o")), root), Some(PathBuf::from("/o/.zshrc")));
        assert_eq!(zshrc_path_for(Some(home), None, Some(Path::new("/o")), root), Some(PathBuf::from("/o/.zshrc")));
        assert_eq!(zshrc_path_for(Some(home), Some(&wrapper), None, root), Some(PathBuf::from("/Users/u/.zshrc")));
        assert_eq!(zshrc_path_for(Some(home), None, None, root), Some(PathBuf::from("/Users/u/.zshrc")));
    }

    #[test]
    fn zshrc_path_unusable_orig_falls_through_to_home() {
        let root = Path::new("/r/shell-integration");
        let home = Path::new("/Users/u");
        let wrapper = root.join("zsh");
        assert_eq!(zshrc_path_for(Some(home), Some(&wrapper), Some(&wrapper), root), Some(PathBuf::from("/Users/u/.zshrc")));
        assert_eq!(zshrc_path_for(Some(home), Some(Path::new("")), Some(Path::new("")), root), Some(PathBuf::from("/Users/u/.zshrc")));
    }

    #[test]
    fn parse_zsh_dir_probe_cases() {
        assert_eq!(parse_zsh_dir_probe("/Users/u\n"), Some(PathBuf::from("/Users/u")));
        assert_eq!(parse_zsh_dir_probe("/Users/u\r\n"), Some(PathBuf::from("/Users/u")));
        assert_eq!(parse_zsh_dir_probe("welcome noise\nmore\n/Users/u/dots\n\n"), Some(PathBuf::from("/Users/u/dots")));
        assert_eq!(parse_zsh_dir_probe("relative/path\n"), None);
        assert_eq!(parse_zsh_dir_probe("/abs\nrelative\n"), None);
        assert_eq!(parse_zsh_dir_probe(""), None);
        assert_eq!(parse_zsh_dir_probe("  \n\r\n"), None);
    }

    #[test]
    fn install_creates_files_and_zshrc_when_missing() {
        let d = tmp("inst-missing");
        let root = d.join("a/b/root");
        let zshrc = d.join("c/d/.zshrc");
        let out = install_zsh_integration(&root, &zshrc).unwrap();
        assert_eq!(out, ZshInstallOutcome::Installed(zshrc.clone()));
        for (name, body) in ZSH_FILES {
            assert_eq!(std::fs::read_to_string(root.join("zsh").join(name)).unwrap(), body, "{name}");
        }
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), BLOCK);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_separates_existing_content_cleanly_and_preserves_bytes() {
        let cases: [(&str, &[u8], &[u8]); 5] = [
            ("empty", b"", b""),
            ("nonl", b"export A=1", b"export A=1\n\n"),
            ("nl", b"export A=1\n", b"export A=1\n\n"),
            ("nlnl", b"export A=1\n\n", b"export A=1\n\n"),
            ("bin", b"x=\xff\xfe\n", b"x=\xff\xfe\n\n"),
        ];
        for (tag, existing, prefix) in cases {
            let d = tmp(&format!("inst-{tag}"));
            let zshrc = d.join(".zshrc");
            std::fs::write(&zshrc, existing).unwrap();
            let out = install_zsh_integration(&d.join("root"), &zshrc).unwrap();
            assert_eq!(out, ZshInstallOutcome::Installed(zshrc.clone()), "{tag}");
            let mut want = prefix.to_vec();
            want.extend_from_slice(BLOCK.as_bytes());
            assert_eq!(std::fs::read(&zshrc).unwrap(), want, "{tag}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn install_is_idempotent() {
        let d = tmp("idem");
        let zshrc = d.join(".zshrc");
        install_zsh_integration(&d.join("root"), &zshrc).unwrap();
        let before = std::fs::read(&zshrc).unwrap();
        let ino = inode(&zshrc);
        std::fs::remove_dir_all(d.join("root/zsh")).unwrap();
        let out = install_zsh_integration(&d.join("root"), &zshrc).unwrap();
        assert_eq!(out, ZshInstallOutcome::AlreadyInstalled(zshrc.clone()));
        assert_eq!(std::fs::read(&zshrc).unwrap(), before);
        assert_eq!(inode(&zshrc), ino, ".zshrc must not be rewritten");
        assert_zsh_files_installed(&d.join("root"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_commented_line_does_not_block_but_uncommented_does() {
        let d = tmp("comment");
        let zshrc = d.join(".zshrc");
        std::fs::write(&zshrc, "  # source ~/x/mterm-integration.zsh\n").unwrap();
        let out = install_zsh_integration(&d.join("root"), &zshrc).unwrap();
        assert!(matches!(out, ZshInstallOutcome::Installed(_)), "{out:?}");
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), format!("  # source ~/x/mterm-integration.zsh\n\n{BLOCK}"));
        let z2 = d.join(".zshrc2");
        let body = b"source ~/custom/mterm-integration.zsh\n";
        std::fs::write(&z2, body).unwrap();
        corrupt_zsh_files(&d.join("root"));
        let ino = inode(&z2);
        let out = install_zsh_integration(&d.join("root"), &z2).unwrap();
        assert_eq!(out, ZshInstallOutcome::AlreadyInstalled(z2.clone()));
        assert_eq!(std::fs::read(&z2).unwrap(), body);
        assert_eq!(inode(&z2), ino, ".zshrc must not be rewritten");
        assert_zsh_files_installed(&d.join("root"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_through_existing_symlink_writes_referent_and_keeps_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = tmp("symlink");
        let real = d.join("dots/zshrc");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "export A=1\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = d.join(".zshrc");
        symlink(&real, &link).unwrap();
        let out = install_zsh_integration(&d.join("root"), &link).unwrap();
        assert_eq!(out, ZshInstallOutcome::Installed(link.clone()));
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), format!("export A=1\n\n{BLOCK}"));
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_through_dangling_symlinks_creates_referent() {
        use std::os::unix::fs::symlink;
        let d = tmp("dangling");
        // relative
        let link = d.join(".zshrc");
        symlink("sub/dir/real_zshrc", &link).unwrap();
        install_zsh_integration(&d.join("root"), &link).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(d.join("sub/dir/real_zshrc")).unwrap(), BLOCK);
        // absolute
        let link2 = d.join(".zshrc_abs");
        let target = d.join("abs/x/real");
        symlink(&target, &link2).unwrap();
        install_zsh_integration(&d.join("root"), &link2).unwrap();
        assert!(std::fs::symlink_metadata(&link2).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), BLOCK);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_rejects_symlink_loop_and_overlong_chain() {
        use std::os::unix::fs::symlink;
        let d = tmp("loop");
        let a = d.join("a");
        let b = d.join("b");
        symlink("b", &a).unwrap();
        symlink("a", &b).unwrap();
        assert!(install_zsh_integration(&d.join("root"), &a).is_err());
        // chain of 41 dangling links exceeds the 40-hop limit
        for i in 0..41 { symlink(format!("l{}", i + 1), d.join(format!("l{i}"))).unwrap(); }
        assert!(install_zsh_integration(&d.join("root"), &d.join("l0")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_leaves_no_stray_temp_files() {
        let d = tmp("stray");
        let zshrc = d.join(".zshrc");
        std::fs::write(&zshrc, "a\n").unwrap();
        install_zsh_integration(&d.join("root"), &zshrc).unwrap();
        let names: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(sorted, vec![".zshrc".to_string(), "root".to_string()], "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_resolves_multi_hop_dangling_chain_relative_to_each_link_parent() {
        use std::os::unix::fs::symlink;
        let d = tmp("multihop");
        let link = d.join(".zshrc");
        symlink("dots/zshrc", &link).unwrap();
        std::fs::create_dir_all(d.join("dots")).unwrap();
        symlink("../real/sub/zshrc", d.join("dots/zshrc")).unwrap();
        let root = d.join("root");
        let out = install_zsh_integration(&root, &link).unwrap();
        assert_eq!(out, ZshInstallOutcome::Installed(link.clone()));
        assert_eq!(std::fs::read_to_string(d.join("real/sub/zshrc")).unwrap(), BLOCK);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(std::fs::symlink_metadata(d.join("dots/zshrc")).unwrap().file_type().is_symlink());
        let mut top: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        top.sort();
        assert_eq!(top, vec![".zshrc", "dots", "real", "root"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_follows_40_link_dangling_chain_but_rejects_41() {
        use std::os::unix::fs::symlink;
        for (n, ok) in [(40usize, true), (41, false)] {
            let d = tmp(&format!("chain{n}"));
            for i in 0..n {
                let to = if i + 1 < n { format!("l{}", i + 1) } else { "end/real".to_string() };
                symlink(to, d.join(format!("l{i}"))).unwrap();
            }
            let res = install_zsh_integration(&d.join("root"), &d.join("l0"));
            if ok {
                res.unwrap();
                assert_eq!(std::fs::read_to_string(d.join("end/real")).unwrap(), BLOCK);
                assert!(std::fs::symlink_metadata(d.join("l0")).unwrap().file_type().is_symlink());
            } else {
                assert!(res.is_err());
                assert!(!d.join("end").exists(), "target must not be created");
            }
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn install_preserves_mode_of_regular_zshrc() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("mode");
        let zshrc = d.join(".zshrc");
        std::fs::write(&zshrc, "a\n").unwrap();
        std::fs::set_permissions(&zshrc, std::fs::Permissions::from_mode(0o600)).unwrap();
        install_zsh_integration(&d.join("root"), &zshrc).unwrap();
        assert_eq!(std::fs::metadata(&zshrc).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), format!("a\n\n{BLOCK}"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_already_installed_via_symlink_returns_link_path() {
        use std::os::unix::fs::symlink;
        let d = tmp("alink");
        let real = d.join("real");
        let body = b"source x/mterm-integration.zsh\n";
        std::fs::write(&real, body).unwrap();
        let link = d.join(".zshrc");
        symlink(&real, &link).unwrap();
        let out = install_zsh_integration(&d.join("root"), &link).unwrap();
        assert_eq!(out, ZshInstallOutcome::AlreadyInstalled(link.clone()));
        assert_eq!(std::fs::read(&real).unwrap(), body);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_non_utf8_zshrc_with_active_line_is_already_installed() {
        let d = tmp("nonutf8-active");
        let zshrc = d.join(".zshrc");
        let body = b"x=\xff\xfe\nsource ~/mterm-integration.zsh\n";
        std::fs::write(&zshrc, body).unwrap();
        let out = install_zsh_integration(&d.join("root"), &zshrc).unwrap();
        assert_eq!(out, ZshInstallOutcome::AlreadyInstalled(zshrc.clone()));
        assert_eq!(std::fs::read(&zshrc).unwrap(), body);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn probe_zdotdir_env_selection() {
        let root = Path::new("/r/shell-integration");
        let wrapper = root.join("zsh");
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(probe_zdotdir_env(Some(Path::new("/z")), Some(Path::new("/o")), root), p("/z"));
        assert_eq!(probe_zdotdir_env(Some(&wrapper), Some(Path::new("/o")), root), p("/o"));
        assert_eq!(probe_zdotdir_env(Some(Path::new("")), Some(Path::new("/o")), root), p("/o"));
        assert_eq!(probe_zdotdir_env(None, Some(Path::new("/o")), root), p("/o"));
        assert_eq!(probe_zdotdir_env(Some(&wrapper), Some(&wrapper), root), None);
        assert_eq!(probe_zdotdir_env(None, None, root), None);
    }

    #[test]
    fn resolve_user_zshrc_with_dispatch() {
        let root = Path::new("/r/shell-integration");
        let home = Path::new("/Users/u");
        let z = Some(Path::new("/z"));
        let o = Some(Path::new("/o"));
        let run = |probe: Option<&str>, zd: Option<&Path>, orig: Option<&Path>| {
            let out = probe.map(str::to_string);
            resolve_user_zshrc_with(Some(home), zd, orig, root, move || out)
        };
        // probe success feeds zdotdir, with orig ignored
        assert_eq!(run(Some("/probe\n"), z, o), Some(PathBuf::from("/probe/.zshrc")));
        let wrapper = root.join("zsh");
        assert_eq!(run(Some(&format!("{}\n", wrapper.display())), z, o), Some(PathBuf::from("/Users/u/.zshrc")));
        // timeout / non-zero (None) -> env fallback
        assert_eq!(run(None, z, o), Some(PathBuf::from("/z/.zshrc")));
        assert_eq!(run(None, Some(&wrapper), o), Some(PathBuf::from("/o/.zshrc")));
        assert_eq!(run(None, None, None), Some(PathBuf::from("/Users/u/.zshrc")));
        // non-absolute / empty stdout -> env fallback
        assert_eq!(run(Some("relative\n"), z, o), Some(PathBuf::from("/z/.zshrc")));
        assert_eq!(run(Some(""), None, o), Some(PathBuf::from("/o/.zshrc")));
        // no HOME
        assert_eq!(resolve_user_zshrc_with(None, z, o, root, || Some("/probe\n".into())), None);
    }
}
