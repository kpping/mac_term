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
    /// `xpixel`/`ypixel`: physical text-area size in pixels for TIOCSWINSZ (spec §3.1.2).
    pub fn spawn(cols: u16, rows: u16, xpixel: u16, ypixel: u16, cwd: Option<&std::path::Path>) -> io::Result<Pty> {
        let plan = crate::integration::plan_default();
        Self::spawn_with(&plan.program, &plan.argv, &plan.env, cwd, cols, rows, xpixel, ypixel)
    }

    /// Spawn `program` with an explicit argv (argv[0] first) and extra environment variables.
    pub fn spawn_with(program: &str, argv: &[String], env: &[(String, String)], cwd: Option<&std::path::Path>, cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> io::Result<Pty> {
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
        // TERM comes from the config; build every string before fork.
        let c_term = CString::new(crate::config::get().term.as_str()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let c_version = CString::new(env!("CARGO_PKG_VERSION")).map_err(|_| io::ErrorKind::InvalidInput)?;
        // The child's whole environment, built here: after fork only async-signal-safe calls are allowed
        // (setenv allocates and could deadlock on a malloc lock held by another thread at fork time).
        use std::os::unix::ffi::OsStrExt;
        let mut vars: Vec<(Vec<u8>, Vec<u8>)> = std::env::vars_os()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())).collect();
        let mut set = |k: &[u8], v: &[u8], only_if_missing: bool| {
            match vars.iter_mut().find(|(ek, _)| ek == k) {
                Some(_) if only_if_missing => {}
                Some(e) => e.1 = v.to_vec(),
                None => vars.push((k.to_vec(), v.to_vec())),
            }
        };
        set(b"TERM", c_term.to_bytes(), false);
        set(b"COLORTERM", b"truecolor", false);
        set(b"TERM_PROGRAM", b"mterm", false);
        set(b"TERM_PROGRAM_VERSION", c_version.to_bytes(), false);
        set(b"LANG", b"en_US.UTF-8", true);
        for (k, v) in &c_env { set(k.to_bytes(), v.to_bytes(), false); }
        let c_vars: Vec<CString> = vars.into_iter().filter_map(|(mut k, v)| {
            k.push(b'='); k.extend_from_slice(&v); CString::new(k).ok()
        }).collect();
        let mut c_envp: Vec<*const libc::c_char> = c_vars.iter().map(|a| a.as_ptr()).collect();
        c_envp.push(std::ptr::null());
        let mut sa_dfl: libc::sigaction = unsafe { std::mem::zeroed() };
        sa_dfl.sa_sigaction = libc::SIG_DFL;
        unsafe { libc::sigemptyset(&mut sa_dfl.sa_mask) };
        sa_dfl.sa_flags = 0;
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: xpixel, ws_ypixel: ypixel };
        let mut fd: RawFd = -1;
        let pid = unsafe {
            libc::forkpty(&mut fd, std::ptr::null_mut(), std::ptr::null_mut(), &ws as *const _ as *mut _)
        };
        match pid {
            -1 => Err(io::Error::last_os_error()),
            0 => unsafe {
                // Enable UTF-8 erase in canonical mode before execve so the child's shell inherits it.
                let mut tio: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(0, &mut tio) == 0 {
                    tio.c_iflag |= libc::IUTF8;
                    libc::tcsetattr(0, libc::TCSANOW, &tio);
                }
                if let Some(d) = &c_cwd { libc::chdir(d.as_ptr()); }
                // The app ignores SIGCHLD to auto-reap; ignored signals survive exec, so undo it.
                libc::sigaction(libc::SIGCHLD, &sa_dfl, std::ptr::null_mut());
                // Rust ignores SIGPIPE at startup; restore it so `yes | head` ends silently.
                libc::sigaction(libc::SIGPIPE, &sa_dfl, std::ptr::null_mut());
                libc::execve(c_prog.as_ptr(), c_ptrs.as_ptr(), c_envp.as_ptr());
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

    pub fn resize(&self, cols: u16, rows: u16, xpixel: u16, ypixel: u16) {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: xpixel, ws_ypixel: ypixel };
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
        let pty = Pty::spawn_with("/bin/sh", &["sh".to_string()], &[], None, 40, 5, 0, 0).unwrap();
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
        let pty = Pty::spawn(60, 10, 0, 0, None).unwrap();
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

    #[test]
    fn pty_enables_iutf8() {
        let argv = ["sh".to_string(), "-c".to_string(), "stty -a; echo DONE".to_string()];
        let pty = Pty::spawn_with("/bin/sh", &argv, &[], None, 80, 10, 0, 0).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !String::from_utf8_lossy(&out).contains("DONE") {
            match pty.read(&mut buf) {
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
            assert!(std::time::Instant::now() < deadline, "timeout; output was: {:?}", String::from_utf8_lossy(&out));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains(" iutf8") && !s.contains("-iutf8"), "expected iutf8 in stty -a, got:\n{s}");
    }

    /// Rust ignores SIGPIPE at startup and ignored signals survive exec. The child must get the
    /// default back, or `yes | head` prints "Broken pipe" instead of `yes` dying silently.
    #[test]
    fn child_has_default_sigpipe() {
        let argv = ["sh".to_string(), "-c".to_string(), "yes | head -n 1; echo DONE".to_string()];
        let pty = Pty::spawn_with("/bin/sh", &argv, &[], None, 80, 10, 0, 0).unwrap();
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
    fn zsh_resize_keeps_history() { resize_keeps_history(Pty::spawn_with("/bin/zsh", &["zsh".into()], &[], None, 40, 10, 0, 0).unwrap(), 600, "PS1='$ '; "); }

    /// Same check with your own login shell and rc files. cargo test --release login_shell -- --ignored
    #[test]
    #[ignore]
    fn login_shell_resize_keeps_history() { resize_keeps_history(Pty::spawn(40, 10, 0, 0, None).unwrap(), 3000, ""); }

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
            pty.resize(c, r, 0, 0);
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
        let pty = Pty::spawn_with(&plan.program, &plan.argv, &env, None, 40, 10, 0, 0).unwrap();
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
            pty.resize(c, r, 0, 0);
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
        let pty = Pty::spawn(80, 24, 0, 0, None).unwrap();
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

/// Phase 2 (RED) tests: physical pixel size, child environment, and a real `tmux` round trip
/// (`.workflow/spec.md` §3.1.1, §3.1.2, §6.5).
#[cfg(test)]
mod tmux_tests {
    use super::*;
    use crate::term::Term;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn winsize(fd: RawFd) -> (u16, u16, u16, u16) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        assert_eq!(r, 0, "TIOCGWINSZ failed: {}", io::Error::last_os_error());
        (ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel)
    }

    #[test]
    fn pty_sets_pixel_winsize() {
        let pty = Pty::spawn_with("/bin/sh", &["sh".to_string()], &[], None, 40, 5, 321, 123).unwrap();
        assert_eq!(winsize(pty.fd), (40, 5, 321, 123), "spawn_with must pass the pixel size to forkpty");
        pty.resize(60, 20, 600, 400);
        assert_eq!(winsize(pty.fd), (60, 20, 600, 400), "resize must pass the pixel size to TIOCSWINSZ");
        // A zoom changes the cell size but not the grid: the pixels alone must update.
        pty.resize(60, 20, 720, 460);
        assert_eq!(winsize(pty.fd), (60, 20, 720, 460));
        pty.resize(1, 1, u16::MAX, u16::MAX);
        assert_eq!(winsize(pty.fd), (1, 1, u16::MAX, u16::MAX));
        // The shell-integration entry point forwards it too.
        let pty = Pty::spawn(80, 24, 640, 384, None).unwrap();
        assert_eq!(winsize(pty.fd), (80, 24, 640, 384));
        // And the child sees the same grid.
        let argv = ["sh".to_string(), "-c".to_string(), "stty size".to_string()];
        let pty = Pty::spawn_with("/bin/sh", &argv, &[], None, 33, 7, 330, 112).unwrap();
        let out = read_until(&pty, "\n", Duration::from_secs(5));
        assert!(out.contains("7 33"), "stty size said {out:?}");
    }

    fn read_until(pty: &Pty, needle: &str, within: Duration) -> String {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + within;
        while !String::from_utf8_lossy(&out).contains(needle) && Instant::now() < deadline {
            match pty.read(&mut buf) { Ok(n) => out.extend_from_slice(&buf[..n]), Err(_) => break }
            std::thread::sleep(Duration::from_millis(10));
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// §3.1.1: TERM comes from the config, COLORTERM / TERM_PROGRAM / TERM_PROGRAM_VERSION are always set.
    #[test]
    fn child_environment_identifies_mterm() {
        let script = "printf 'ENV<%s|%s|%s|%s>' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\"";
        let argv = ["sh".to_string(), "-c".to_string(), script.to_string()];
        let pty = Pty::spawn_with("/bin/sh", &argv, &[], None, 80, 10, 0, 0).unwrap();
        let out = read_until(&pty, ">", Duration::from_secs(5));
        let want = format!("ENV<{}|truecolor|mterm|{}>", crate::config::get().term, env!("CARGO_PKG_VERSION"));
        assert!(out.contains(&want), "expected {want:?} in {out:?}");
    }

    // ------------------------------------------------------------------ real tmux

    fn find_tmux() -> Option<std::path::PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for d in std::env::split_paths(&path) {
            let p = d.join("tmux");
            if p.is_file() { return Some(p); }
        }
        let p = std::path::PathBuf::from("/opt/homebrew/bin/tmux");
        p.is_file().then_some(p)
    }

    /// A private tmux server (own socket). Dropping it always runs `kill-server`, within 5 seconds.
    struct Server { tmux: std::path::PathBuf, sock: String }
    impl Server {
        fn command(&self) -> Command {
            let mut c = Command::new(&self.tmux);
            c.env_remove("TMUX").env_remove("TMUX_PANE").args(["-L", &self.sock]);
            c
        }
        /// Run a tmux command against this server; stdout, with a 5 second deadline.
        fn run(&self, args: &[&str]) -> String {
            let mut child = self.command().args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run tmux");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait().expect("wait tmux") {
                    Some(_) => break,
                    None if Instant::now() > deadline => { let _ = child.kill(); break; }
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            let out = child.wait_with_output().expect("tmux output");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            // tmux leaves its socket file behind when it is killed: remember where it is, then remove it.
            let socket = self.run(&["display-message", "-p", "#{socket_path}"]);
            if let Ok(mut child) = self.command().arg("kill-server").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if matches!(child.try_wait(), Ok(Some(_))) { break; }
                    if Instant::now() > deadline { let _ = child.kill(); let _ = child.wait(); break; }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            if socket.ends_with(&self.sock) { let _ = std::fs::remove_file(&socket); }
        }
    }

    fn row_text(t: &Term, r: usize) -> String {
        t.grid[r].cells.iter().filter(|c| c.attrs & crate::term::WIDE_CONT == 0).map(|c| c.ch).collect::<String>().trim_end().to_string()
    }
    fn screen(t: &Term) -> String { (0..t.rows).map(|r| row_text(t, r)).collect::<Vec<_>>().join("\n") }
    /// A column that holds `│` on each of the first `rows` rows (a vertical pane border).
    fn border_col(t: &Term, rows: usize) -> Option<usize> {
        (0..t.cols).find(|&c| (0..rows).all(|r| t.grid[r].cells[c].ch == '│'))
    }

    /// A PTY, the terminal emulator fed from it, and the loop that answers its queries like the app does.
    struct Session { pty: Pty, term: Term, parser: vte::Parser, buf: Vec<u8>, alive: bool }
    impl Session {
        fn pump(&mut self, ms: u64) {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end && self.alive {
                loop {
                    match self.pty.read(&mut self.buf) {
                        Ok(0) => break,
                        Ok(n) => self.parser.advance(&mut self.term, &self.buf[..n]),
                        Err(_) => { self.alive = false; break }
                    }
                }
                if !self.term.reply.is_empty() { let r = std::mem::take(&mut self.term.reply); let _ = self.pty.write_all(&r); }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn wait(&mut self, what: &str, secs: u64, cond: impl Fn(&Term) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(secs);
            loop {
                self.pump(25);
                if cond(&self.term) { return; }
                assert!(Instant::now() < deadline && self.alive, "timeout waiting for {what}; child alive: {}; screen:\n{}", self.alive, screen(&self.term));
            }
        }
    }

    #[test]
    fn tmux_real_pty_roundtrip() {
        let Some(tmux) = find_tmux() else { eprintln!("tmux not found in $PATH or /opt/homebrew/bin: skipping"); return };
        let sock = format!("mterm-test-{}", std::process::id());
        let server = Server { tmux: tmux.clone(), sock: sock.clone() }; // its Drop kills the server on every exit path
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let script = format!("echo MAIN-BEFORE; exec /usr/bin/env -u TMUX -u TMUX_PANE {} -L {} -f /dev/null new-session",
            quote(&tmux.to_string_lossy()), quote(&sock));
        let (cols, rows) = (100u16, 30u16);
        let pty = Pty::spawn_with("/bin/sh", &["sh".to_string(), "-c".to_string(), script], &[("LANG".to_string(), "en_US.UTF-8".to_string())],
            None, cols, rows, cols * 8, rows * 16).unwrap();
        let mut term = Term::new(cols as usize, rows as usize, 1000);
        term.cell_px = (8, 16);
        let mut s = Session { pty, term, parser: vte::Parser::new(), buf: vec![0u8; 16384], alive: true };

        // --- Attach: tmux draws its status line on the alternate screen.
        s.wait("the tmux status line", 10, |t| t.on_alt && row_text(t, (rows - 1) as usize).contains("[0]"));

        // --- DA1 must have told tmux the terminal supports margins and rectangular editing.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut features = String::new();
        while Instant::now() < deadline {
            s.pump(50);
            features = server.run(&["display", "-p", "#{client_termfeatures}"]);
            if features.split(',').any(|f| f == "margins") && features.split(',').any(|f| f == "rectfill") { break; }
        }
        let list: Vec<&str> = features.split(',').collect();
        assert!(list.contains(&"margins"), "DA1 must advertise 21 (margins): client_termfeatures = {features:?}");
        assert!(list.contains(&"rectfill"), "DA1 must advertise 28 (rectfill): client_termfeatures = {features:?}");
        assert!(!list.contains(&"sixel"), "DA1 must not advertise sixel: {features:?}");

        // --- Vertical split: a full-height `│` border must be drawn without gaps.
        server.run(&["split-window", "-h"]);
        s.wait("the vertical pane border", 10, |t| border_col(t, (rows - 1) as usize).is_some());
        let border = border_col(&s.term, (rows - 1) as usize).unwrap();
        assert!((30..70).contains(&border), "the border sits in the middle of the window, not at {border}");
        assert_eq!(server.run(&["list-panes", "-F", "#{pane_id}"]).lines().count(), 2);

        // --- Resize mid-session: tmux redraws at the new size.
        s.pty.resize(80, 24, 80 * 8, 24 * 16);
        s.term.cell_px = (8, 16);
        s.term.resize(80, 24);
        s.wait("the redraw after resize", 10, |t| t.rows == 24 && row_text(t, 23).contains("[0]") && border_col(t, 23).is_some());
        assert_eq!(winsize(s.pty.fd), (80, 24, 640, 384));
        let term = &s.term;
        assert!(term.cur_row < term.rows && term.cur_col < term.cols);
        for (r, row) in term.grid.iter().enumerate() {
            for (c, cell) in row.cells.iter().enumerate() {
                if cell.attrs & crate::term::WIDE != 0 { assert!(c + 1 < term.cols && row.cells[c + 1].attrs & crate::term::WIDE_CONT != 0, "orphan WIDE at ({r},{c})"); }
            }
        }

        // --- Detach: the main screen comes back exactly as it was, with no tmux state left behind.
        server.run(&["detach-client"]);
        s.wait("the client to exit after detach", 10, |t| !t.on_alt);
        s.pump(300);
        let term = &s.term;
        assert!(!term.on_alt);
        assert_eq!(row_text(term, 0), "MAIN-BEFORE", "the main screen is restored\n{}", screen(term));
        assert!(screen(term).contains("[detached"), "tmux's exit message lands on the main screen\n{}", screen(term));
        assert_eq!((term.cols, term.rows), (80, 24));
        assert!(term.cur_row < term.rows && term.cur_col < term.cols && term.cursor_visible);
        assert!(!term.left_right_margins, "margins are off again");
        assert_eq!(term.mouse, crate::term::MouseMode::Off);
        assert!(!term.bracketed_paste && !term.focus_events && !term.app_cursor && !term.origin);
        assert_eq!(term.progress, crate::term::ProgressState::None);
        assert_eq!(term.modify_other_keys, 0);
        assert_eq!(term.kitty_flags(), 0);
    }
}

/// Phase 2 (RED) tests: codepoint-level Backspace through the injected zsh integration
/// (`.workflow/spec.md` §4.2).
#[cfg(test)]
mod zsh_backspace_tests {
    use super::*;
    use crate::term::{Term, WIDE_CONT};
    use std::time::{Duration, Instant};

    struct Cfg<'a> {
        root_sub: &'a str, zshenv: &'a str, zprofile: &'a str, rc_dir: &'a str, rc: &'a str,
        no_orig_zdotdir: bool, expect_integrated: bool, env: Vec<(&'a str, &'a str)>,
    }
    impl Default for Cfg<'_> {
        fn default() -> Self {
            Cfg { root_sub: "", zshenv: "", zprofile: "", rc_dir: "", rc: "", no_orig_zdotdir: false, expect_integrated: true, env: vec![] }
        }
    }

    struct Z { pty: Pty, term: Term, parser: vte::Parser, buf: Vec<u8>, raw: Vec<u8>, tmp: std::path::PathBuf }

    impl Drop for Z { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.tmp); } }

    impl Z {
        /// Launch the real injected /bin/zsh with a temp HOME whose .zshrc is `PS1='> '` + `setopt COMBINING_CHARS` + `extra_rc`.
        fn start(tag: &str, extra_rc: &str) -> Z { Z::start_cfg(tag, Cfg::default(), extra_rc) }

        fn start_cfg(tag: &str, cfg: Cfg, extra_rc: &str) -> Z {
            use crate::integration::plan_for;
            let tmp = std::env::temp_dir().join(format!("mterm-test-{}-bs-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp).unwrap();
            if !cfg.zshenv.is_empty() { std::fs::write(tmp.join(".zshenv"), cfg.zshenv).unwrap(); }
            if !cfg.zprofile.is_empty() { std::fs::write(tmp.join(".zprofile"), cfg.zprofile).unwrap(); }
            let rc_dir = if cfg.rc_dir.is_empty() { tmp.clone() } else { tmp.join(cfg.rc_dir) };
            std::fs::create_dir_all(&rc_dir).unwrap();
            let rc = if cfg.rc.is_empty() { format!("PS1='> '\nsetopt COMBINING_CHARS\n{extra_rc}\n") } else { format!("{}\n{extra_rc}\n", cfg.rc) };
            std::fs::write(rc_dir.join(".zshrc"), rc).unwrap();
            let root = tmp.join(if cfg.root_sub.is_empty() { "cache" } else { cfg.root_sub });
            let plan = plan_for("/bin/zsh", &root);
            assert!(plan.integration.is_some(), "zsh integration not applied (is MTERM_NO_INTEGRATION set in your environment?)");
            let mut env = plan.env.clone();
            env.push(("HOME".into(), tmp.to_string_lossy().into_owned()));
            env.push(("LANG".into(), "en_US.UTF-8".into()));
            env.push(("LC_ALL".into(), "en_US.UTF-8".into()));
            // Do not inherit the developer's settings: the user's rc chain is only our temp HOME, and the
            // opt-out is explicitly off unless a test's .zshrc turns it on.
            env.retain(|(k, _)| k != "MTERM_ORIG_ZDOTDIR");
            if cfg.no_orig_zdotdir { env.push(("MTERM_ORIG_ZDOTDIR".into(), String::new())); }
            else { env.push(("MTERM_ORIG_ZDOTDIR".into(), tmp.to_string_lossy().into_owned())); }
            env.push(("MTERM_NO_CODEPOINT_BACKSPACE".into(), String::new()));
            for (k, v) in cfg.env { env.push((k.into(), v.into())); }
            let pty = Pty::spawn_with(&plan.program, &plan.argv, &env, None, 80, 24, 0, 0).unwrap();
            let mut z = Z { pty, term: Term::new(80, 24, 1000), parser: vte::Parser::new(), buf: vec![0u8; 8192], raw: Vec::new(), tmp };
            if cfg.expect_integrated {
                z.wait("the initial prompt", 10, |z| z.term.integrated && z.term.at_prompt && z.row(z.term.cur_row) == ">");
            } else {
                z.wait("the initial prompt (not integrated)", 10, |z| z.row(z.term.cur_row) == ">");
            }
            z
        }

        /// Send a command and wait for a marker output line (does not require OSC 133 prompt marks).
        fn run_plain(&mut self, cmd: &str, marker: &str) {
            self.send(format!("{cmd}\r").as_bytes());
            self.wait(&format!("marker {marker:?}"), 8, |z| z.has_line(marker));
        }

        fn pump(&mut self, ms: u64) {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                while let Ok(n) = self.pty.read(&mut self.buf) {
                    if n == 0 { break; }
                    self.raw.extend_from_slice(&self.buf[..n]);
                    self.parser.advance(&mut self.term, &self.buf[..n]);
                }
                if !self.term.reply.is_empty() { let r = std::mem::take(&mut self.term.reply); let _ = self.pty.write_all(&r); }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Row text with combining marks, no trailing blanks.
        fn row(&self, r: usize) -> String {
            self.term.grid[r].cells.iter().filter(|c| c.attrs & WIDE_CONT == 0).map(|c| {
                let mut s = c.ch.to_string();
                s.extend(self.term.cluster(c.ext));
                s
            }).collect::<String>().trim_end().to_string()
        }

        fn all(&self) -> String {
            let t = &self.term;
            let first = t.scrolled_total - t.scrollback.len() as u64;
            t.text_range((first, 0), (t.scrolled_total + t.rows as u64 - 1, t.cols - 1))
        }

        fn has_line(&self, want: &str) -> bool { self.all().lines().any(|l| l.trim() == want) }
        fn count_line(&self, want: &str) -> usize { self.all().lines().filter(|l| l.trim() == want).count() }

        fn wait(&mut self, what: &str, secs: u64, cond: impl Fn(&Z) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(secs);
            loop {
                self.pump(20);
                if cond(self) { return; }
                assert!(Instant::now() < deadline, "timeout waiting for {what}; cursor ({},{}); row {:?}\nscreen:\n{}",
                    self.term.cur_row, self.term.cur_col, self.row(self.term.cur_row), self.all());
            }
        }

        fn send(&mut self, b: &[u8]) { self.pty.write_all(b).unwrap(); }

        /// Wait until the prompt row (the cursor's row) shows exactly `text` and the cursor is at `col`.
        fn expect_row(&mut self, text: &str, col: usize) {
            let t = text.to_string();
            self.wait(&format!("prompt row {text:?} with cursor at col {col}"), 5, move |z| z.row(z.term.cur_row) == t && z.term.cur_col == col);
        }

        /// Send `\r` and wait until `out` is an output line and the shell is at a prompt again.
        fn enter_expect(&mut self, out: &str) {
            self.send(b"\r");
            self.wait(&format!("output line {out:?}"), 8, |z| z.has_line(out) && z.term.at_prompt);
        }

        /// Run a command line and wait for its marker output line.
        fn run(&mut self, cmd: &str, marker: &str) {
            self.send(format!("{cmd}\r").as_bytes());
            self.wait(&format!("marker {marker:?}"), 8, |z| z.has_line(marker) && z.term.at_prompt);
        }

        fn cell(&self, col: usize) -> crate::term::Cell { self.term.grid[self.term.cur_row].cells[col] }

        /// Type `text`, then press Backspace once per entry of `steps`, checking the row text and cursor column after each.
        fn bs_sequence(&mut self, text: &str, typed_col: usize, steps: &[(&str, usize)]) {
            self.send(text.as_bytes());
            let typed = format!("> {text}");
            self.expect_row(&typed, typed_col);
            for (row, col) in steps {
                self.send(b"\x7f");
                self.expect_row(row.trim_end(), *col);
            }
        }
    }

    #[test]
    fn injected_zsh_backspace_deletes_combining_mark_only() {
        let mut z = Z::start("cluster", "");

        // ใช่ -> ใช -> ใ -> (empty)
        z.send("ใช่".as_bytes());
        z.expect_row("> ใช่", 4);
        assert_eq!(z.cell(2).ch, 'ใ');
        assert_eq!(z.cell(3).ch, 'ช');
        assert_eq!(z.term.cluster(z.cell(3).ext), &['่']);
        z.send(b"\x7f");
        z.expect_row("> ใช", 4);
        assert_eq!(z.cell(3).ch, 'ช');
        assert_eq!(z.cell(3).ext, 0, "the tone mark is gone, the consonant stays");
        z.send(b"\x7f");
        z.expect_row("> ใ", 3);
        assert_eq!(z.cell(3).ch, ' ');
        z.send(b"\x7f");
        z.expect_row(">", 2);

        // ที่ -> ที -> ท -> (empty)
        z.bs_sequence("ที่", 3, &[("> ที", 3), ("> ท", 3), (">", 2)]);
        // น้ำ -> น้ -> น -> (empty)
        z.bs_sequence("น้ำ", 4, &[("> น้", 3), ("> น", 3), (">", 2)]);

        // Emoji VS16 fallback: the whole cluster goes in one Backspace.
        z.send("echo X\u{2764}\u{FE0F}".as_bytes());
        z.wait("echo X❤️ typed", 5, |z| z.row(z.term.cur_row).starts_with("> echo X\u{2764}"));
        z.send(b"\x7f");
        // zsh counts ❤️ as 1 column but mTerm widens it, so only the row text is checked, not the cursor column.
        z.wait("> echo X", 5, |z| z.row(z.term.cur_row) == "> echo X");
        assert!(!z.row(z.term.cur_row).contains('\u{2764}'), "no stranded ❤ cell: {:?}", z.row(z.term.cur_row));
        z.enter_expect("X");

        z.run("[[ -o combiningchars ]] && echo CC_ON", "CC_ON");
    }

    #[test]
    fn injected_zsh_backspace_midline_isearch_and_vi_mode() {
        // ---- emacs mode: mid-line edit and Ctrl-R
        let mut z = Z::start("midline", "");
        z.send("echo ใช่ก".as_bytes());
        z.expect_row("> echo ใช่ก", 10);
        z.send(b"\x1b[D");
        z.expect_row("> echo ใช่ก", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใชก", 9);
        z.send("้".as_bytes());
        z.expect_row("> echo ใช้ก", 9);
        z.enter_expect("ใช้ก");

        z.run("echo ISEARCH_OK", "ISEARCH_OK");
        assert_eq!(z.count_line("ISEARCH_OK"), 1);
        z.send(b"\x12");
        z.send(b"ISEARCH_X");
        z.wait("failing isearch", 5, |z| z.all().contains("failing bck-i-search: ISEARCH_X"));
        z.send(b"\x7f");
        z.wait("isearch prompt after Backspace", 5, |z| {
            let s = z.all();
            s.contains("bck-i-search: ISEARCH_") && !s.contains("failing") && !s.contains("ISEARCH_X")
        });
        z.send(b"\r");
        z.wait("ISEARCH_OK twice", 8, |z| z.count_line("ISEARCH_OK") == 2 && z.term.at_prompt);
        drop(z);

        // ---- a copied keymap (`bindkey -A`) keeps working: the thingy identity is untouched
        let mut z = Z::start("keymap", "bindkey -N mymap emacs\nbindkey -A mymap main");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.enter_expect("ใช");
        drop(z);

        // ---- vi mode
        let mut z = Z::start("vi", "bindkey -v\nKEYTIMEOUT=1");
        // viins: one codepoint
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.enter_expect("ใช");

        // vicmd: ^? is not a delete
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x1b");
        z.pump(250);
        z.send(b"\x7f");
        z.pump(300);
        assert_eq!(z.row(z.term.cur_row), "> echo ใช่", "vicmd Backspace must not delete");
        z.enter_expect("ใช่");

        // viins insert-start boundary
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x1b");
        z.pump(250);
        z.send(b"a");
        z.pump(100);
        z.send("ที่".as_bytes());
        z.wait("ที่ typed", 5, |z| z.row(z.term.cur_row) == "> echo ใช่ที่");
        z.send(b"\x7f");
        z.wait("> echo ใช่ที", 5, |z| z.row(z.term.cur_row) == "> echo ใช่ที");
        z.send(b"\x7f");
        z.wait("> echo ใช่ท", 5, |z| z.row(z.term.cur_row) == "> echo ใช่ท");
        z.send(b"\x7f");
        z.wait("> echo ใช่", 5, |z| z.row(z.term.cur_row) == "> echo ใช่");
        z.send(b"\x7f");
        z.pump(400);
        assert_eq!(z.row(z.term.cur_row), "> echo ใช่", "insert-start stops Backspace");
        z.send(b"\r");
        z.wait("second ใช่ output line", 8, |z| z.count_line("ใช่") == 2 && z.term.at_prompt);
    }

    #[test]
    fn injected_zsh_backspace_wrappers_and_opt_out() {
        // ---- post-integration wrapper that calls `zle -R` (zsh-autosuggestions style)
        let mut z = Z::start("wrapper", "");
        z.run("zle -A backward-delete-char _t_orig; _t_wrap() { _mt_hit=1; zle _t_orig -- \"$@\"; zle -R; }; zle -N backward-delete-char _t_wrap; echo WRAP_DEFINED", "WRAP_DEFINED");
        z.raw.clear();
        z.send("echo ที่ก".as_bytes());
        z.expect_row("> echo ที่ก", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ที่", 8);
        z.send(b"\x7f");
        z.expect_row("> echo ที", 8);
        z.pump(200);
        let raw = String::from_utf8_lossy(&z.raw).into_owned();
        assert!(!raw.contains("<0e"), "hex markup leaked into the output: {raw:?}");
        z.send(" HIT=$_mt_hit".as_bytes());
        z.enter_expect("ที HIT=1");
        drop(z);

        // ---- a pre-integration user wrapper is chained: it still runs AND codepoint backspace works
        let mut z = Z::start("userwrap", "_user_bdc() { _user_hit=1; zle .backward-delete-char -- \"$@\"; }\nzle -N backward-delete-char _user_bdc");
        z.run("zmodload zsh/zleparameter; echo \"W=$widgets[backward-delete-char]\"", "W=user:_mterm_wrap_bdc");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.send(" HIT=$_user_hit".as_bytes());
        z.enter_expect("ใช HIT=1");
        drop(z);

        // ---- a custom keybinding is untouched
        let mut z = Z::start("custombind", "my_widget() { :; }\nzle -N my-widget my_widget\nbindkey '^?' my-widget");
        z.run("bindkey '^?'", "\"^?\" my-widget");
        drop(z);

        // ---- opt-out
        let mut z = Z::start("optout", "MTERM_NO_CODEPOINT_BACKSPACE=1");
        z.run("zmodload zsh/zleparameter; echo \"W=$widgets[backward-delete-char]\"", "W=builtin");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใ", 8);
        z.enter_expect("ใ");
    }

    // ---------------- AC3 additions

    #[test]
    fn injected_zsh_preexisting_vi_wrapper_is_chained() {
        let mut z = Z::start("viwrap", "_user_vbdc() { _user_vhit=1; zle .vi-backward-delete-char -- \"$@\"; }\nzle -N vi-backward-delete-char _user_vbdc\nbindkey -v\nKEYTIMEOUT=1");
        z.run("zmodload zsh/zleparameter; echo \"W=$widgets[vi-backward-delete-char]\"", "W=user:_mterm_wrap_vbdc");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.send(" HIT=$_user_vhit".as_bytes());
        z.enter_expect("ใช HIT=1");
    }

    #[test]
    fn injected_zsh_preexisting_zle_r_wrapper_leaves_no_hex_markup_on_screen() {
        let mut z = Z::start("prezler", "_user_bdc() { zle .backward-delete-char -- \"$@\"; zle -R; }\nzle -N backward-delete-char _user_bdc");
        z.send("echo ที่".as_bytes());
        z.expect_row("> echo ที่", 8);
        z.send(b"\x7f");
        z.expect_row("> echo ที", 8);
        z.pump(300);
        assert_eq!(z.row(z.term.cur_row), "> echo ที");
        assert!(!z.all().contains("<0e"), "hex markup left on the final screen:\n{}", z.all());
    }

    #[test]
    fn injected_zsh_resourcing_integration_is_idempotent() {
        let mut z = Z::start("resource", "_user_bdc() { _user_hit=1; zle .backward-delete-char -- \"$@\"; }\nzle -N backward-delete-char _user_bdc");
        let path = z.tmp.join("cache/zsh/mterm-integration.zsh").to_string_lossy().into_owned();
        z.run("zmodload zsh/zleparameter; echo \"W0=$widgets[backward-delete-char] O0=$widgets[_mterm_orig_bdc]\"", "W0=user:_mterm_wrap_bdc O0=user:_user_bdc");
        z.run(&format!("unset _MTERM_ZSH_INTEGRATED; source '{path}'; echo \"W1=$widgets[backward-delete-char] O1=$widgets[_mterm_orig_bdc]\""), "W1=user:_mterm_wrap_bdc O1=user:_user_bdc");
        // layer another wrapper on top, then re-source again
        z.run(&format!("zle -A backward-delete-char _t_o; _t_w() {{ zle _t_o -- \"$@\"; }}; zle -N backward-delete-char _t_w; unset _MTERM_ZSH_INTEGRATED; source '{path}'; echo \"W2=$widgets[backward-delete-char] O2=$widgets[_mterm_orig_bdc]\""), "W2=user:_t_w O2=user:_user_bdc");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.send(" HIT=$_user_hit".as_bytes());
        z.enter_expect("ใช HIT=1");
        assert!(!z.all().contains("maximum nested function level"), "recursion:\n{}", z.all());
    }

    #[test]
    fn injected_zsh_preexisting_wrapper_deletes_whole_emoji_vs16_cluster() {
        let mut z = Z::start("preemoji", "_user_bdc() { zle .backward-delete-char -- \"$@\"; }\nzle -N backward-delete-char _user_bdc");
        z.send("echo X\u{2764}\u{FE0F}".as_bytes());
        z.wait("echo X❤️ typed", 5, |z| z.row(z.term.cur_row).starts_with("> echo X\u{2764}"));
        z.send(b"\x7f");
        z.wait("> echo X", 5, |z| z.row(z.term.cur_row) == "> echo X");
        assert!(!z.row(z.term.cur_row).contains('\u{2764}'), "no stranded ❤: {:?}", z.row(z.term.cur_row));
    }

    // ---------------- AC2

    #[test]
    fn injected_zsh_works_with_space_in_root_and_shwordsplit() {
        let cfg = Cfg {
            root_sub: "Application Support/mterm/shell-integration",
            zshenv: "setopt shwordsplit\n",
            zprofile: "ZPROFILE_MARK=1\n",
            ..Cfg::default()
        };
        let mut z = Z::start_cfg("sp ace", cfg, "");
        assert!(z.term.integrated, "OSC 133 must be active");
        z.run("echo \"ZP=$ZPROFILE_MARK\"", "ZP=1");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.enter_expect("ใช");
    }

    // ---------------- AC5

    #[test]
    fn injected_zsh_term_dumb_is_not_integrated() {
        let cfg = Cfg { expect_integrated: false, env: vec![("TERM", "dumb")], ..Cfg::default() };
        let mut z = Z::start_cfg("dumb", cfg, "TERM=dumb\nsetopt zle");
        z.run_plain("zmodload zsh/zleparameter; echo \"I=${_MTERM_ZSH_INTEGRATED-unset} W=${widgets[backward-delete-char]-none}\"", "I=unset W=builtin");
        z.run_plain("[[ $PS1 == *133*B* ]] && echo PS1_MARKED || echo PS1_PLAIN", "PS1_PLAIN");
    }

    #[test]
    fn injected_zsh_unset_term_with_nounset_is_clean() {
        let mut z = Z::start("nounset", "unset TERM\nsetopt nounset");
        z.run("zmodload zsh/zleparameter; echo \"I=$_MTERM_ZSH_INTEGRATED W=$widgets[backward-delete-char]\"", "I=1 W=user:_mterm_backward_delete_char");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        assert!(!z.all().contains("parameter not set"), "nounset error:\n{}", z.all());
    }

    // ---------------- AC6

    #[test]
    fn injected_zsh_honors_xdg_zdotdir_from_zshenv() {
        let cfg = Cfg {
            zshenv: "export ZDOTDIR=\"${ZDOTDIR:-$HOME/.config/zsh}\"\n",
            rc_dir: ".config/zsh",
            rc: "PS1='> '; setopt COMBINING_CHARS; XDG_LOADED=1",
            no_orig_zdotdir: true,
            ..Cfg::default()
        };
        let mut z = Z::start_cfg("xdg", cfg, "");
        assert!(z.term.integrated, "OSC 133 must be active");
        z.run("echo \"X=$XDG_LOADED\"", "X=1");
        z.run("[[ $ZDOTDIR == $HOME/.config/zsh ]] && echo ZD_OK || echo \"ZD_BAD=$ZDOTDIR\"", "ZD_OK");
        z.send("echo ใช่".as_bytes());
        z.expect_row("> echo ใช่", 9);
        z.send(b"\x7f");
        z.expect_row("> echo ใช", 9);
        z.enter_expect("ใช");
    }
}

/// AC4: manual sourcing inside an isolated tmux server (skipped when tmux is not installed).
#[cfg(test)]
mod zsh_tmux_tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    struct Tmux { sock: String, home: std::path::PathBuf }
    impl Tmux {
        fn cmd(&self) -> Command {
            let mut c = Command::new("tmux");
            c.args(["-u", "-L", &self.sock, "-f", "/dev/null"]);
            c.env("HOME", &self.home).env("LC_ALL", "en_US.UTF-8").env("LANG", "en_US.UTF-8")
                .env_remove("ZDOTDIR").env_remove("MTERM_ORIG_ZDOTDIR").env_remove("MTERM_NO_CODEPOINT_BACKSPACE").env_remove("TMUX");
            c.stdin(Stdio::null());
            c
        }
        fn keys(&self, literal: bool, k: &str) {
            let mut c = self.cmd();
            c.arg("send-keys").args(["-t", "t"]);
            if literal { c.arg("-l"); }
            c.arg(k);
            assert!(c.status().unwrap().success());
        }
        fn first_line(&self) -> String {
            let out = self.cmd().args(["capture-pane", "-p", "-t", "t"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").trim_end().to_string()
        }
        fn wait_line(&self, want: &str) {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                if self.first_line() == want { return; }
                assert!(Instant::now() < end, "timeout waiting for pane line {want:?}; got {:?}", self.first_line());
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
    impl Drop for Tmux {
        fn drop(&mut self) {
            let _ = self.cmd().arg("kill-server").status();
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[test]
    fn manual_sourcing_in_tmux_deletes_combining_marks_per_codepoint() {
        if Command::new("tmux").arg("-V").stdout(Stdio::null()).stderr(Stdio::null()).status().map_or(true, |s| !s.success()) {
            eprintln!("tmux not installed; skipping");
            return;
        }
        let pid = std::process::id();
        let home = std::env::temp_dir().join(format!("mterm-test-{pid}-tmux"));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // Install the scripts exactly where mTerm puts them, then source the file by hand.
        let root = crate::integration::integration_root_for(Some(&home));
        let plan = crate::integration::plan_for("/bin/zsh", &root);
        assert!(plan.integration.is_some(), "zsh integration not applied (is MTERM_NO_INTEGRATION set?)");
        // The documented snippet from the README, literally (the shell expands $HOME).
        std::fs::write(home.join(".zshrc"), concat!(
            "PS1='> '\nsetopt COMBINING_CHARS\nbindkey -e\n",
            "[[ -r \"$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh\" ]] && \\\n",
            "  source \"$HOME/Library/Application Support/mterm/shell-integration/zsh/mterm-integration.zsh\"\n")).unwrap();
        let t = Tmux { sock: format!("mterm-test-{pid}"), home };
        let st = t.cmd().args(["new-session", "-d", "-s", "t", "-x", "80", "-y", "24", "/bin/zsh -i"]).status().unwrap();
        assert!(st.success());
        t.wait_line(">");
        t.keys(true, "ใช่");
        t.wait_line("> ใช่");
        t.keys(false, "BSpace");
        t.wait_line("> ใช");
        t.keys(false, "BSpace");
        t.wait_line("> ใ");
        t.keys(false, "C-u");
        t.wait_line(">");
        t.keys(true, "ที่");
        t.wait_line("> ที่");
        t.keys(false, "BSpace");
        t.wait_line("> ที");
    }
}
