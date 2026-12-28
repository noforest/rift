//! Starts the programs a user configures, without lending them Rift's own permissions.
//!
//! macOS holds an app responsible for what it starts: a program would control the Mac and see the
//! screen as Rift does, and any process can ask Rift, over its Mach service, to run one.
use std::ffi::{CString, c_int};
use std::io::{self, Read, pipe};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Output};
use std::ptr;

use nix::libc::{self, posix_spawnattr_t};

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

/// `Command::output`, for a program that gets none of Rift's permissions.
pub fn output(program: &str, args: &[String]) -> io::Result<Output> {
    let argv = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(CString::new)
        .collect::<Result<Vec<_>, _>>()?;
    let env = std::env::vars_os()
        .map(|(key, value)| CString::new([key.as_bytes(), b"=", value.as_bytes()].concat()))
        .collect::<Result<Vec<_>, _>>()?;
    let pointers = |strings: &[CString]| -> Vec<*mut libc::c_char> {
        strings.iter().map(|s| s.as_ptr().cast_mut()).chain([ptr::null_mut()]).collect()
    };
    let (argv_ptrs, env_ptrs) = (pointers(&argv), pointers(&env));

    let (mut stdout, stdout_end) = pipe()?;
    let (mut stderr, stderr_end) = pipe()?;
    let mut pid = 0;
    unsafe {
        let mut attr: posix_spawnattr_t = std::mem::zeroed();
        check(libc::posix_spawnattr_init(&mut attr))?;
        let mut files: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        let mut spawned = check(libc::posix_spawn_file_actions_init(&mut files));
        if spawned.is_ok() {
            spawned = (|| {
                disclaim(&mut attr)?;
                // As Command does: Rust ignores SIGPIPE, the program must not.
                let mut signals: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut signals);
                check(libc::posix_spawnattr_setsigmask(&mut attr, &signals))?;
                libc::sigaddset(&mut signals, libc::SIGPIPE);
                check(libc::posix_spawnattr_setsigdefault(&mut attr, &signals))?;
                let flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                    | libc::POSIX_SPAWN_SETSIGMASK
                    | libc::POSIX_SPAWN_SETSIGDEF;
                check(libc::posix_spawnattr_setflags(&mut attr, flags as _))?;
                check(libc::posix_spawn_file_actions_addopen(
                    &mut files,
                    0,
                    c"/dev/null".as_ptr(),
                    libc::O_RDONLY,
                    0,
                ))?;
                for (end, fd) in [(&stdout_end, 1), (&stderr_end, 2)] {
                    check(libc::posix_spawn_file_actions_adddup2(&mut files, end.as_raw_fd(), fd))?;
                }
                check(libc::posix_spawnp(
                    &mut pid,
                    argv[0].as_ptr(),
                    &files,
                    &attr,
                    argv_ptrs.as_ptr(),
                    env_ptrs.as_ptr(),
                ))
            })();
            libc::posix_spawn_file_actions_destroy(&mut files);
        }
        libc::posix_spawnattr_destroy(&mut attr);
        spawned?;
    }
    drop((stdout_end, stderr_end));

    // Both at once: a program blocks on the one nobody reads.
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        stderr.read_to_end(&mut text).map(|_| text)
    });
    let mut text = Vec::new();
    let read = stdout.read_to_end(&mut text);
    let errors = errors.join().unwrap_or_else(|_| Ok(Vec::new()));
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    read?;
    Ok(Output {
        status: ExitStatus::from_raw(status),
        stdout: text,
        stderr: errors?,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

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
    fn no_other_code_starts_a_configured_program() {
        // Command cannot disclaim: only Rift itself and tools at a fixed path go through it.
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
        assert_eq!(found, ["\"/usr/bin/curl\"", "LAUNCHCTL_PATH", "exe", "std::env::current_exe("]);
    }
}
