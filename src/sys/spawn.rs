//! Starts programs, Rift's own helpers included, without lending them Rift's permissions.
//!
//! macOS holds an app responsible for what it starts: a program would control the Mac and see the
//! screen as Rift does, and any process can ask Rift, over its Mach service, to run one.
//! Rift's helpers keep their permissions, as macOS knows them by their signature. A file put in
//! their place does not.
use std::ffi::{CString, OsStr, OsString, c_int};
use std::fs::File;
use std::io::{self, Read, pipe};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Output};
use std::ptr;

use nix::libc::{self, pid_t, posix_spawnattr_t};

unsafe extern "C" {
    fn responsibility_spawnattrs_setdisclaim(attr: *mut posix_spawnattr_t, disclaim: c_int)
    -> c_int;
}

fn check(code: c_int) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code)) }
}

/// Have what `attr` starts answer for itself. Do not start it if this fails.
pub fn disclaim(attr: &mut posix_spawnattr_t) -> io::Result<()> {
    check(unsafe { responsibility_spawnattrs_setdisclaim(attr, 1) })
}

/// A program started with none of Rift's permissions. As with `std::process::Child`, dropping it
/// neither stops nor reaps it.
pub struct Child {
    pid: pid_t,
    status: Option<ExitStatus>,
}

impl Child {
    pub fn id(&self) -> pid_t { self.pid }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_with(0).map(|status| status.expect("a blocking wait gives a status"))
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> { self.wait_with(libc::WNOHANG) }

    fn wait_with(&mut self, options: c_int) -> io::Result<Option<ExitStatus>> {
        while self.status.is_none() {
            let mut status = 0;
            match unsafe { libc::waitpid(self.pid, &mut status, options) } {
                0 => break,
                pid if pid > 0 => self.status = Some(ExitStatus::from_raw(status)),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
        Ok(self.status)
    }

    pub fn kill(&mut self) -> io::Result<()> {
        // Once reaped, the pid can belong to another program.
        if self.try_wait()?.is_none() && unsafe { libc::kill(self.pid, libc::SIGKILL) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Start `argv` with `files` as its standard input, output and error, and nothing else open.
/// `own_group` keeps signals meant for Rift's process group from reaching it.
pub fn spawn(
    argv: &[&OsStr],
    extra_env: Option<(&str, &str)>,
    files: [BorrowedFd; 3],
    own_group: bool,
) -> io::Result<Child> {
    let argv = argv
        .iter()
        .map(|arg| CString::new(arg.as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(program) = argv.first() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let extra = extra_env.map(|(key, value)| (OsString::from(key), OsString::from(value)));
    let env = std::env::vars_os()
        .filter(|(key, _)| extra.as_ref().is_none_or(|(extra, _)| key != extra))
        .chain(extra.clone())
        .map(|(key, value)| CString::new([key.as_bytes(), b"=", value.as_bytes()].concat()))
        .collect::<Result<Vec<_>, _>>()?;
    let pointers = |strings: &[CString]| -> Vec<*mut libc::c_char> {
        strings.iter().map(|s| s.as_ptr().cast_mut()).chain([ptr::null_mut()]).collect()
    };
    let (argv_ptrs, env_ptrs) = (pointers(&argv), pointers(&env));

    let mut pid = 0;
    unsafe {
        let mut attr: posix_spawnattr_t = std::mem::zeroed();
        check(libc::posix_spawnattr_init(&mut attr))?;
        let mut actions: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        let mut spawned = check(libc::posix_spawn_file_actions_init(&mut actions));
        if spawned.is_ok() {
            spawned = (|| {
                disclaim(&mut attr)?;
                // As Command does: Rust ignores SIGPIPE, the program must not.
                let mut signals: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut signals);
                check(libc::posix_spawnattr_setsigmask(&mut attr, &signals))?;
                libc::sigaddset(&mut signals, libc::SIGPIPE);
                check(libc::posix_spawnattr_setsigdefault(&mut attr, &signals))?;
                let mut flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                    | libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_SETSIGDEF;
                if own_group {
                    flags |= libc::POSIX_SPAWN_SETPGROUP;
                    check(libc::posix_spawnattr_setpgroup(&mut attr, 0))?;
                }
                check(libc::posix_spawnattr_setflags(&mut attr, flags as _))?;
                for (file, fd) in files.iter().zip(0..) {
                    check(libc::posix_spawn_file_actions_adddup2(
                        &mut actions,
                        file.as_raw_fd(),
                        fd,
                    ))?;
                }
                check(libc::posix_spawnp(
                    &mut pid,
                    program.as_ptr(),
                    &actions,
                    &attr,
                    argv_ptrs.as_ptr(),
                    env_ptrs.as_ptr(),
                ))
            })();
            libc::posix_spawn_file_actions_destroy(&mut actions);
        }
        libc::posix_spawnattr_destroy(&mut attr);
        spawned?;
    }
    Ok(Child { pid, status: None })
}

/// `Command::output`, for a program that gets none of Rift's permissions.
pub fn output(program: &str, args: &[String]) -> io::Result<Output> {
    let argv: Vec<&OsStr> =
        std::iter::once(program).chain(args.iter().map(String::as_str)).map(OsStr::new).collect();
    let null = File::open("/dev/null")?;
    let (mut stdout, stdout_end) = pipe()?;
    let (mut stderr, stderr_end) = pipe()?;
    let files = [null.as_fd(), stdout_end.as_fd(), stderr_end.as_fd()];
    let mut child = spawn(&argv, None, files, false)?;
    drop((stdout_end, stderr_end));

    // Both at once: a program blocks on the one nobody reads.
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        stderr.read_to_end(&mut text).map(|_| text)
    });
    let mut text = Vec::new();
    let read = stdout.read_to_end(&mut text);
    let errors = errors.join().unwrap_or_else(|_| Ok(Vec::new()));
    let status = child.wait()?;
    read?;
    Ok(Output { status, stdout: text, stderr: errors? })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Output { output("sh", &["-c".into(), script.into()]).unwrap() }

    #[test]
    fn a_program_gives_its_output_and_status() {
        let out = sh("echo out; echo err >&2; cat; exit 3");
        assert_eq!((out.stdout, out.stderr), (b"out\n".to_vec(), b"err\n".to_vec()));
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(sh("printf %s \"$HOME\"").stdout, std::env::var("HOME").unwrap().as_bytes());
        // More than a pipe holds, on both.
        let out = sh("head -c 300000 /dev/zero >&2; head -c 300000 /dev/zero");
        assert_eq!((out.stdout.len(), out.stderr.len()), (300_000, 300_000));
        assert_eq!(output("rift-no-such-program", &[]).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(output("true", &["nul\0".into()]).is_err());
    }

    #[test]
    fn a_child_is_stopped_and_reaped_once() {
        let null = File::open("/dev/null").unwrap();
        let argv = ["sh", "-c", "[ \"$RIFT_A\" = b ] && exec sleep 30"].map(OsStr::new);
        let mut child = spawn(&argv, Some(("RIFT_A", "b")), [null.as_fd(); 3], true).unwrap();
        assert_eq!(unsafe { libc::getpgid(child.id()) }, child.id());
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(child.try_wait().unwrap(), None);
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(child.try_wait().unwrap().is_some());
        child.kill().unwrap();
    }

    #[test]
    fn no_other_code_starts_a_program_that_can_change() {
        // Command cannot disclaim: only macOS's own tools, at a fixed path, go through it.
        fn visit(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()) {
                if entry.is_dir() {
                    visit(&entry, found);
                } else if entry.extension() == Some(OsStr::new("rs")) && !entry.ends_with("spawn.rs")
                {
                    let text = std::fs::read_to_string(&entry).unwrap();
                    found.extend(
                        text.split("Command::new(")
                            .skip(1)
                            .map(|rest| rest.split(')').next().unwrap().to_string()),
                    );
                }
            }
        }
        let mut found = Vec::new();
        visit(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut found);
        found.sort();
        assert_eq!(found, ["\"/usr/bin/curl\"", "LAUNCHCTL_PATH"]);
    }
}
