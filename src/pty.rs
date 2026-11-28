//! Minimal PTY wrapper over forkpty(3).
use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;

pub struct Pty {
    pub fd: RawFd,
    pub pid: libc::pid_t,
    /// False once another owner (a dispatch source cancel handler) is responsible for closing fd.
    owns_fd: bool,
}

impl Pty {
    /// Start the user's shell, with prompt-mark integration for zsh and bash.
    pub fn spawn(cols: u16, rows: u16, cwd: Option<&std::path::Path>) -> io::Result<Pty> {
        let plan = crate::integration::plan_default();
        Self::spawn_with(&plan.program, &plan.argv, &plan.env, cwd, cols, rows)
    }

    /// Spawn `program` with an explicit argv (argv[0] first) and extra environment variables.
    pub fn spawn_with(program: &str, argv: &[String], env: &[(String, String)], cwd: Option<&std::path::Path>, cols: u16, rows: u16) -> io::Result<Pty> {
        // Prepare everything that allocates BEFORE fork.
        let c_prog = CString::new(program).map_err(|_| io::ErrorKind::InvalidInput)?;
        let c_argv: Vec<CString> = argv.iter().map(|a| CString::new(a.as_str()).unwrap()).collect();
        let mut c_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|a| a.as_ptr()).collect();
        c_ptrs.push(std::ptr::null());
        let c_env: Vec<(CString, CString)> = env.iter()
            .map(|(k, v)| (CString::new(k.as_str()).unwrap(), CString::new(v.as_str()).unwrap())).collect();
        // No cwd to inherit (first window, e.g. launched from Finder where cwd is "/"): use $HOME.
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let cwd = cwd.map(|p| p.to_path_buf()).or(home);
        let c_cwd = cwd.and_then(|p| CString::new(p.as_os_str().as_encoded_bytes()).ok());
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        let mut fd: RawFd = -1;
        let pid = unsafe {
            libc::forkpty(&mut fd, std::ptr::null_mut(), std::ptr::null_mut(), &ws as *const _ as *mut _)
        };
        match pid {
            -1 => Err(io::Error::last_os_error()),
            0 => unsafe {
                libc::setenv(c"TERM".as_ptr(), c"xterm-256color".as_ptr(), 1);
                libc::setenv(c"COLORTERM".as_ptr(), c"truecolor".as_ptr(), 1);
                libc::setenv(c"LANG".as_ptr(), c"en_US.UTF-8".as_ptr(), 0);
                for (k, v) in &c_env { libc::setenv(k.as_ptr(), v.as_ptr(), 1); }
                if let Some(d) = &c_cwd { libc::chdir(d.as_ptr()); }
                // The app ignores SIGCHLD to auto-reap; ignored signals survive exec, so undo it.
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                // Rust ignores SIGPIPE at startup; restore it so `yes | head` ends silently.
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::execv(c_prog.as_ptr(), c_ptrs.as_ptr());
                libc::_exit(127)
            },
            pid => {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                Ok(Pty { fd, pid, owns_fd: true })
            }
        }
    }

    /// Non-blocking read. Ok(0) = would block / nothing; Err = child gone.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return if n == 0 { Err(io::ErrorKind::UnexpectedEof.into()) } else { Ok(n as usize) };
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::WouldBlock { Ok(0) } else { Err(e) }
    }

    pub fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = unsafe { libc::write(self.fd, data.as_ptr().cast(), data.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::WouldBlock => {
                        // Wait until writable instead of spinning.
                        let mut p = libc::pollfd { fd: self.fd, events: libc::POLLOUT, revents: 0 };
                        unsafe { libc::poll(&mut p, 1, 100) };
                    }
                    io::ErrorKind::Interrupted => {}
                    _ => return Err(e),
                }
            } else {
                data = &data[n as usize..];
            }
        }
        Ok(())
    }

    /// Current working directory of the shell (so a new tab can open in the same place).
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let n = unsafe { libc::proc_pidinfo(self.pid, libc::PROC_PIDVNODEPATHINFO, 0, (&mut info as *mut libc::proc_vnodepathinfo).cast(), size) };
        if n < size { return None; }
        let bytes: Vec<u8> = info.pvi_cdir.vip_path.iter().flat_map(|row| row.iter()).map(|&c| c as u8).take_while(|&b| b != 0).collect();
        if bytes.is_empty() { return None; }
        Some(std::path::PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Hand the fd's lifetime to someone else (the dispatch source cancel handler closes it).
    /// The child is still signalled and reaped on drop.
    /// Name of the program in the foreground of this terminal, if it isn't the shell itself
    /// (a running command, ssh, an editor...). None when the shell is idle at its prompt.
    pub fn foreground_job(&self) -> Option<String> {
        let pg = unsafe { libc::tcgetpgrp(self.fd) };
        if pg <= 0 || pg == self.pid { return None; }
        Some(friendly_name(pg))
    }

    pub fn release_fd(&mut self) -> RawFd { self.owns_fd = false; self.fd }

    pub fn resize(&self, cols: u16, rows: u16) {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(self.fd, libc::TIOCSWINSZ, &ws) };
    }
}

/// A readable name for a process. The kernel's name is the executable's file name, which for
/// versioned installs is useless ("2.1.332"): then use argv[0], then the install folder.
fn friendly_name(pid: libc::pid_t) -> String {
    let mut buf = [0u8; 256];
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let kernel = if n > 0 { String::from_utf8_lossy(&buf[..n as usize]).into_owned() } else { String::new() };
    let (exec_path, argv0) = proc_args(pid).unwrap_or_default();
    let base = |p: &str| p.rsplit('/').next().unwrap_or("").to_string();
    let version_like = |s: &str| s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit());
    let mut name = kernel;
    if version_like(&name) { name = base(&argv0); }
    if version_like(&name) {
        // .../claude/versions/2.1.332 -> "claude": the nearest folder that isn't just "versions".
        name = exec_path.rsplit('/').skip(1).find(|d| !d.is_empty() && !d.eq_ignore_ascii_case("versions") && !d.eq_ignore_ascii_case("bin"))
            .unwrap_or("").to_string();
    }
    pretty_name(&name)
}

/// Known programs get their product name.
fn pretty_name(name: &str) -> String {
    match name {
        "" => "a process".to_string(),
        "claude" => "Claude Code".to_string(),
        n => n.to_string(),
    }
}

/// (executable path, argv[0]) of a process, via KERN_PROCARGS2.
fn proc_args(pid: libc::pid_t) -> Option<(String, String)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0usize;
    unsafe {
        if libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) != 0 || size < 8 { return None; }
        let mut buf = vec![0u8; size];
        if libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) != 0 { return None; }
        buf.truncate(size);
        // Layout: argc (i32), exec path, NUL padding, then argv[0], argv[1], ... each NUL-terminated.
        let rest = &buf[4..];
        let end = rest.iter().position(|&b| b == 0)?;
        let exec = String::from_utf8_lossy(&rest[..end]).into_owned();
        let after = &rest[end..];
        let start = after.iter().position(|&b| b != 0)?;
        let after = &after[start..];
        let end = after.iter().position(|&b| b == 0).unwrap_or(after.len());
        Some((exec, String::from_utf8_lossy(&after[..end]).into_owned()))
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        unsafe {
            if self.owns_fd { libc::close(self.fd); }
            libc::kill(self.pid, libc::SIGHUP);
            libc::waitpid(self.pid, std::ptr::null_mut(), libc::WNOHANG);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{Term, WIDE_CONT};

    /// An idle shell has no foreground job; a running command is reported by name.
    #[test]
    fn foreground_job_names_the_running_command() {
        let pty = Pty::spawn_with("/bin/sh", &["sh".to_string()], &[], None, 40, 5).unwrap();
        let wait = |want: bool| {
            for _ in 0..100 {
                if pty.foreground_job().is_some() == want { return; }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            panic!("foreground_job never became {}", if want { "Some" } else { "None" });
        };
        wait(false);
        pty.write_all(b"sleep 3\n").unwrap();
        wait(true);
        assert_eq!(pty.foreground_job().as_deref(), Some("sleep"));
        pty.write_all(b"\x03").unwrap(); // Ctrl+C ends it; the shell is idle again
        wait(false);
    }

    #[test]
    fn friendly_names() {
        assert_eq!(pretty_name("claude"), "Claude Code");
        assert_eq!(pretty_name("vim"), "vim");
        assert_eq!(pretty_name(""), "a process");
        // This test process: the kernel name is a real program name, not version-like.
        let me = friendly_name(std::process::id() as libc::pid_t);
        assert!(!me.is_empty() && !me.starts_with(|c: char| c.is_ascii_digit()), "{me}");
        let (exec, argv0) = proc_args(std::process::id() as libc::pid_t).unwrap();
        assert!(exec.starts_with('/') && !argv0.is_empty(), "{exec} {argv0}");
    }

    /// A versioned install path (".../claude/versions/2.1.332") must not be reported as "2.1.332".
    #[test]
    fn versioned_install_is_named_after_its_folder() {
        let dir = std::env::temp_dir().join(format!("mterm-test-{}", std::process::id())).join("claude/versions");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("2.1.332");
        std::fs::copy("/bin/sleep", &exe).unwrap();
        let _ = std::process::Command::new("codesign").args(["--force", "--sign", "-"]).arg(&exe).output();
        let mut child = std::process::Command::new(&exe).arg("5").spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let name = friendly_name(child.id() as libc::pid_t);
        let _ = child.kill();
        let _ = std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
        assert_eq!(name, "Claude Code");
    }

    /// Real shell on a real PTY: multilingual text must round-trip through the parser into the grid.
    #[test]
    fn shell_roundtrip_thai_cjk() {
        let pty = Pty::spawn(60, 10, None).unwrap();
        let mut term = Term::new(60, 10, 100);
        let mut parser = vte::Parser::new();
        pty.write_all("printf 'OUT:%s\\n' 'ที่นี่ 日本語 中文'\r".as_bytes()).unwrap();
        let mut buf = [0u8; 8192];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let text = |t: &Term| -> String {
            (0..t.rows).map(|r| {
                t.grid[r].cells.iter().filter(|c| c.attrs & WIDE_CONT == 0).map(|c| {
                    let mut s = c.ch.to_string();
                    s.extend(t.cluster(c.ext));
                    s
                }).collect::<String>()
            }).collect::<Vec<_>>().join("\n")
        };
        loop {
            if let Ok(n) = pty.read(&mut buf) { if n > 0 { parser.advance(&mut term, &buf[..n]); } }
            if !term.reply.is_empty() { let r = std::mem::take(&mut term.reply); pty.write_all(&r).unwrap(); }
            let t = text(&term);
            if t.lines().any(|l| l.starts_with("OUT:ที่นี่ 日本語 中文")) { return; }
            assert!(std::time::Instant::now() < deadline, "timeout; screen was:\n{t}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Rust ignores SIGPIPE at startup and ignored signals survive exec. The child must get the
    /// default back, or `yes | head` prints "Broken pipe" instead of `yes` dying silently.
    #[test]
    fn child_has_default_sigpipe() {
        let argv = ["sh".to_string(), "-c".to_string(), "yes | head -n 1; echo DONE".to_string()];
        let pty = Pty::spawn_with("/bin/sh", &argv, &[], None, 80, 10).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !String::from_utf8_lossy(&out).contains("DONE") {
            match pty.read(&mut buf) {
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => break, // child exited and the PTY closed
            }
            assert!(std::time::Instant::now() < deadline, "timeout; output was: {:?}", String::from_utf8_lossy(&out));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("DONE"), "output was: {text:?}");
        assert!(!text.contains("Broken pipe"), "SIGPIPE is ignored in the child; output was: {text:?}");
    }

    /// Real zsh + resizes: SIGWINCH makes zsh redraw its prompt; earlier output must survive.
    #[test]
    fn zsh_resize_keeps_history() { resize_keeps_history(Pty::spawn_with("/bin/zsh", &["zsh".into()], &[], None, 40, 10).unwrap(), 600, "PS1='$ '; "); }

    /// Same check with your own login shell and rc files. cargo test --release login_shell -- --ignored
    #[test]
    #[ignore]
    fn login_shell_resize_keeps_history() { resize_keeps_history(Pty::spawn(40, 10, None).unwrap(), 3000, ""); }

    fn resize_keeps_history(pty: Pty, startup_ms: u64, prelude: &str) {
        let mut term = Term::new(40, 10, 1000);
        let mut parser = vte::Parser::new();
        let mut buf = [0u8; 8192];
        let mut pump = |term: &mut Term, ms: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                while let Ok(n) = pty.read(&mut buf) { if n == 0 { break; } parser.advance(term, &buf[..n]); }
                if !term.reply.is_empty() { let r = std::mem::take(&mut term.reply); pty.write_all(&r).unwrap(); }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let all = |t: &Term| -> String {
            let first = t.scrolled_total - t.scrollback.len() as u64;
            t.text_range((first, 0), (t.scrolled_total + t.rows as u64 - 1, t.cols - 1))
        };
        pump(&mut term, startup_ms);
        pty.write_all(format!("{prelude}for i in $(seq 1 30); do echo line-$i; done\r").as_bytes()).unwrap();
        pump(&mut term, 800);
        let missing = |t: &Term| -> Vec<usize> {
            let s = all(t);
            (1..=30).filter(|i| !s.lines().any(|l| l.trim() == format!("line-{i}"))).collect()
        };
        assert!(missing(&term).is_empty(), "before resize: {:?}\n{}", missing(&term), all(&term));
        for (c, r) in [(30, 10), (20, 6), (50, 12), (15, 8), (60, 10), (25, 4), (80, 24)] {
            pty.resize(c, r);
            term.resize(c as usize, r as usize);
            pump(&mut term, 500);
            let m = missing(&term);
            assert!(m.is_empty(), "after resize to {c}x{r}: lost {m:?}\n{}", all(&term));
        }
    }

    /// Launch `shell` through the real injection (temp HOME with a simple PS1), check the
    /// integration took effect, then resize repeatedly: no output lost, no ghost prompts.
    fn injected_shell_survives_resizes(shell: &str, rc_file: &str, tag: &str) {
        use crate::integration::plan_for;
        let tmp = std::env::temp_dir().join(format!("mterm-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // A 31-cell prompt: wraps onto 2-4 rows at the narrow widths below, which is what makes
        // ghost prompts possible.
        std::fs::write(tmp.join(rc_file), "PS1='PROMPT-0123456789-ABCDEFGHIJ> '\n").unwrap();
        let plan = plan_for(shell, &tmp.join("cache"));
        assert!(plan.integration.is_some(), "{shell}: integration not applied");
        let mut env = plan.env.clone();
        env.push(("HOME".into(), tmp.to_string_lossy().into_owned()));
        let pty = Pty::spawn_with(&plan.program, &plan.argv, &env, None, 40, 10).unwrap();
        let mut term = Term::new(40, 10, 1000);
        let mut parser = vte::Parser::new();
        let mut buf = [0u8; 8192];
        let mut pump = |term: &mut Term, ms: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                while let Ok(n) = pty.read(&mut buf) { if n == 0 { break; } parser.advance(term, &buf[..n]); }
                if !term.reply.is_empty() { let r = std::mem::take(&mut term.reply); pty.write_all(&r).unwrap(); }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let all = |t: &Term| -> String {
            let first = t.scrolled_total - t.scrollback.len() as u64;
            t.text_range((first, 0), (t.scrolled_total + t.rows as u64 - 1, t.cols - 1))
        };
        pump(&mut term, 1500);
        assert!(term.integrated, "{tag}: no OSC 133 marks seen. screen:\n{}", all(&term));
        assert!(term.at_prompt, "{tag}: not at_prompt after startup");
        assert!(all(&term).contains("PROMPT-0123456789-ABCDEFGHIJ>"), "{tag}: your rc (PS1) was not applied:\n{}", all(&term));
        pty.write_all(b"for i in $(seq 1 30); do echo line-$i; done\r").unwrap();
        pump(&mut term, 800);
        assert!(term.at_prompt, "{tag}: should be back at a prompt after the command finished");
        let check = |t: &Term, what: &str| {
            let s = all(t);
            let missing: Vec<usize> = (1..=30).filter(|i| !s.lines().any(|l| l.trim() == format!("line-{i}"))).collect();
            assert!(missing.is_empty(), "{tag} {what}: lost {missing:?}\n{s}");
            // Exactly two: the echoed `for` command line and the live prompt. More = ghosts.
            let prompts = s.matches("PROMPT-0123456789-ABCDEFGHIJ>").count();
            assert_eq!(prompts, 2, "{tag} {what}: ghost/duplicate prompts ({prompts})\n{s}");
        };
        check(&term, "before resize");
        let control = std::env::var_os("MTERM_TEST_IGNORE_MARKS").is_some();
        for (c, r) in [(30, 10), (14, 6), (50, 12), (9, 8), (60, 10), (25, 4), (80, 24), (12, 5), (40, 10)] {
            pty.resize(c, r);
            if control { term.at_prompt = false; } // control run: behave as if marks were absent
            term.resize(c as usize, r as usize);
            pump(&mut term, 400);
            check(&term, &format!("after resize to {c}x{r}"));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn injected_zsh_marks_and_resize() { injected_shell_survives_resizes("/bin/zsh", ".zshrc", "zsh"); }

    #[test]
    fn injected_bash_marks_and_resize() { injected_shell_survives_resizes("/bin/bash", ".bash_profile", "bash"); }
}


#[cfg(test)]
mod real_env {
    use super::*;
    use crate::term::Term;
    /// Your actual $SHELL, rc files and theme through the injection. Run:
    /// cargo test real_login_shell_injection -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_login_shell_injection() {
        let plan = crate::integration::plan_default();
        println!("integration: {:?}, program {}", plan.integration, plan.program);
        let pty = Pty::spawn(80, 24, None).unwrap();
        let mut term = Term::new(80, 24, 1000);
        let mut parser = vte::Parser::new();
        let mut buf = [0u8; 8192];
        let mut pump = |term: &mut Term, ms: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                while let Ok(n) = pty.read(&mut buf) { if n == 0 { break; } parser.advance(term, &buf[..n]); }
                if !term.reply.is_empty() { let r = std::mem::take(&mut term.reply); pty.write_all(&r).unwrap(); }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        pump(&mut term, 4000);
        println!("marks seen: integrated={} at_prompt={}", term.integrated, term.at_prompt);
        pty.write_all(b"echo \"ZDOTDIR=[$ZDOTDIR] HISTFILE=[$HISTFILE] TERM_PROGRAM=[$TERM_PROGRAM] ORIG=[$MTERM_ORIG_ZDOTDIR]\"\r").unwrap();
        pump(&mut term, 800);
        let first = term.scrolled_total - term.scrollback.len() as u64;
        let txt = term.text_range((first, 0), (term.scrolled_total + 23, 79));
        for l in txt.lines().filter(|l| l.contains("ZDOTDIR=") || l.contains("➜") || l.contains("%") || l.contains("$")) { println!("SCREEN: {l}"); }
    }
}
