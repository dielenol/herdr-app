//! Starting programs. The app has no console on Windows, so each console
//! program it starts (git, hc, curl) would open a window of its own.

use std::ffi::OsStr;
use std::process::Command;

pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[derive(Clone, Copy)]
pub(crate) enum Output {
    Null,
    Piped,
}

/// A detached session prevents captured commands from opening the app's
/// controlling terminal, even if a shell explicitly opens /dev/tty.
#[cfg(not(target_os = "macos"))]
pub(crate) fn spawn_detached(
    program: impl AsRef<OsStr>,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    cwd: Option<&std::path::Path>,
    stdout: Output,
    stderr: Output,
) -> std::io::Result<std::process::Child> {
    use std::process::Stdio;
    let stdio = |output| match output {
        Output::Null => Stdio::null(),
        Output::Piped => Stdio::piped(),
    };
    let mut cmd = command(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(stdio(stdout))
        .stderr(stdio(stderr));
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and runs only in the new child.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
}

#[cfg(target_os = "macos")]
pub(crate) use macos::spawn_detached;

#[cfg(target_os = "macos")]
mod macos {
    use super::Output;
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitStatus;
    use std::ptr;

    // From Darwin's <sys/spawn.h> and <spawn.h>. addchdir_np is available since 10.15.
    const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;
    unsafe extern "C" {
        fn posix_spawn_file_actions_addchdir_np(
            actions: *mut libc::posix_spawn_file_actions_t,
            path: *const libc::c_char,
        ) -> libc::c_int;
    }

    // The posix_spawn family returns an error number directly.
    fn check(rc: libc::c_int) -> io::Result<()> {
        if rc == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(rc)) }
    }

    struct Attributes(libc::posix_spawnattr_t);

    impl Attributes {
        fn detached() -> io::Result<Self> {
            let mut raw = ptr::null_mut();
            // SAFETY: the output slots are writable. The guard takes ownership
            // after successful init and destroys the handle on every exit.
            unsafe {
                check(libc::posix_spawnattr_init(&mut raw))?;
                let mut attr = Self(raw);
                let mut signals = 0;
                if libc::sigemptyset(&mut signals) == -1 || libc::sigaddset(&mut signals, libc::SIGPIPE) == -1 {
                    return Err(io::Error::last_os_error());
                }
                check(libc::posix_spawnattr_setsigdefault(&mut attr.0, &signals))?;
                let flags = POSIX_SPAWN_SETSID | libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETSIGDEF;
                check(libc::posix_spawnattr_setflags(&mut attr.0, flags as libc::c_short))?;
                Ok(attr)
            }
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
        }
    }

    struct FileActions(libc::posix_spawn_file_actions_t);

    impl FileActions {
        fn new(cwd: Option<&Path>) -> io::Result<Self> {
            let mut raw = ptr::null_mut();
            // SAFETY: init writes a fresh handle. addchdir_np copies its path.
            unsafe {
                check(libc::posix_spawn_file_actions_init(&mut raw))?;
                let mut actions = Self(raw);
                if let Some(cwd) = cwd {
                    let path = CString::new(cwd.as_os_str().as_bytes())?;
                    check(posix_spawn_file_actions_addchdir_np(&mut actions.0, path.as_ptr()))?;
                }
                actions.open_null(libc::STDIN_FILENO, libc::O_RDONLY)?;
                Ok(actions)
            }
        }

        fn open_null(&mut self, fd: RawFd, flags: libc::c_int) -> io::Result<()> {
            unsafe {
                check(libc::posix_spawn_file_actions_addopen(
                    &mut self.0, fd, c"/dev/null".as_ptr(), flags, 0,
                ))
            }
        }

        fn output(&mut self, fd: RawFd, output: Output) -> io::Result<Option<(File, OwnedFd)>> {
            match output {
                Output::Null => {
                    self.open_null(fd, libc::O_WRONLY)?;
                    Ok(None)
                }
                Output::Piped => {
                    let (reader, writer) = std::io::pipe()?;
                    // std creates close-on-exec pipes. Keep *both* ends above
                    // stderr even if the parent was launched missing a stdio FD.
                    let reader = above_stdio(reader.into())?;
                    let writer = above_stdio(writer.into())?;
                    unsafe {
                        check(libc::posix_spawn_file_actions_adddup2(&mut self.0, writer.as_raw_fd(), fd))?;
                    }
                    Ok(Some((reader.into(), writer)))
                }
            }
        }
    }

    impl Drop for FileActions {
        fn drop(&mut self) {
            unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
        }
    }

    fn above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
        if fd.as_raw_fd() > libc::STDERR_FILENO {
            return Ok(fd);
        }
        // SAFETY: duplicate the live FD into a new, independently owned slot.
        let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    fn pointers(strings: &[CString]) -> Vec<*mut libc::c_char> {
        // Darwin declares mutable strings, but posix_spawnp only reads them.
        strings.iter().map(|s| s.as_ptr().cast_mut()).chain(std::iter::once(ptr::null_mut())).collect()
    }

    pub(crate) fn spawn_detached(
        program: impl AsRef<OsStr>,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        cwd: Option<&Path>,
        stdout: Output,
        stderr: Output,
    ) -> io::Result<DetachedChild> {
        let program = CString::new(program.as_ref().as_bytes())?;
        let args = args.into_iter().map(|arg| CString::new(arg.as_ref().as_bytes()));
        let argv = std::iter::once(Ok(program)).chain(args).collect::<Result<Vec<_>, _>>()?;
        // setup and core discovery update PATH from other threads. Own the
        // snapshot obtained under std's environment lock across posix_spawnp.
        let envp = std::env::vars_os()
            .map(|(mut key, value)| {
                key.push("=");
                key.push(value);
                CString::new(key.into_vec())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let args = pointers(&argv);
        let env = pointers(&envp);
        let attr = Attributes::detached()?;
        let mut actions = FileActions::new(cwd)?;
        let out = actions.output(libc::STDOUT_FILENO, stdout)?;
        let err = actions.output(libc::STDERR_FILENO, stderr)?;
        let mut pid = 0;
        // SAFETY: buffers, file actions, attributes and both pipe writers
        // stay alive through the call. On success the kernel owns the duplicates.
        unsafe {
            check(libc::posix_spawnp(
                &mut pid, argv[0].as_ptr(), &actions.0, &attr.0, args.as_ptr(), env.as_ptr(),
            ))?;
        }
        Ok(DetachedChild {
            pid,
            status: None,
            stdout: out.map(|(reader, _)| reader),
            stderr: err.map(|(reader, _)| reader),
        })
    }

    #[derive(Debug)]
    pub(crate) struct DetachedChild {
        pid: libc::pid_t,
        status: Option<ExitStatus>,
        pub(crate) stdout: Option<File>,
        pub(crate) stderr: Option<File>,
    }

    impl DetachedChild {
        pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.waitpid(libc::WNOHANG)
        }

        pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
            Ok(self.waitpid(0)?.expect("blocking waitpid returned zero"))
        }

        fn waitpid(&mut self, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
            if self.status.is_some() {
                return Ok(self.status);
            }
            loop {
                let mut status = 0;
                match unsafe { libc::waitpid(self.pid, &mut status, options) } {
                    -1 => {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                    0 => return Ok(None),
                    _ => {
                        self.status = Some(ExitStatus::from_raw(status));
                        return Ok(self.status);
                    }
                }
            }
        }

        pub(crate) fn kill(&mut self) -> io::Result<()> {
            // Once reaped, the PID is available for reuse. Before that it is
            // also the process group created by POSIX_SPAWN_SETSID.
            if self.status.is_some() {
                return Ok(());
            }
            if unsafe { libc::kill(-self.pid, libc::SIGKILL) } == -1 &&
                unsafe { libc::kill(self.pid, libc::SIGKILL) } == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{macos::DetachedChild, spawn_detached, Output::{Null, Piped}};
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{self, BufRead, BufReader, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    fn read(mut pipe: File) -> Vec<u8> {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn check_output(mut child: DetachedChild) -> Vec<u8> {
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let err = std::thread::spawn(move || read(stderr));
        let bytes = read(stdout);
        let err = err.join().unwrap();
        assert!(child.wait().unwrap().success(), "{}", String::from_utf8_lossy(&err));
        bytes
    }

    #[test]
    fn child_is_session_leader_without_a_controlling_terminal() {
        let script = r#"
import errno, os
assert os.getsid(0) == os.getpid()
try:
    os.open('/dev/tty', os.O_RDONLY)
except OSError as e:
    assert e.errno == errno.ENXIO, e
else:
    raise AssertionError('has a controlling terminal')
"#;
        check_output(spawn_detached("/usr/bin/python3", ["-I", "-S", "-c", script], None, Piped, Piped).unwrap());
    }

    #[test]
    fn cwd_and_missing_cwd() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").canonicalize().unwrap();
        let child = spawn_detached("/bin/pwd", ["-P"], Some(&cwd), Piped, Piped).unwrap();
        assert_eq!(check_output(child).strip_suffix(b"\n"), Some(cwd.as_os_str().as_bytes()));
        // A normal file cannot serve as the working directory either.
        for (invalid, errno) in [
            (cwd.join("missing-spawn-directory"), libc::ENOENT),
            (cwd.join("spawn.rs"), libc::ENOTDIR),
        ] {
            let error = spawn_detached("/bin/sh", ["-c", "exit 0"], Some(&invalid), Piped, Piped).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno));
        }
    }

    #[test]
    fn null_stdin_large_pipes_and_exit_status() {
        let script = r#"
import os
assert os.read(0, 1) == b''
assert os.path.sameopenfile(0, os.open('/dev/null', os.O_RDONLY))
os.write(1, b'x' * 131072)
os.write(2, b'y' * 131073)
raise SystemExit(23)
"#;
        let mut child = spawn_detached("/usr/bin/python3", ["-I", "-S", "-c", script], None, Piped, Piped).unwrap();
        let stderr = child.stderr.take().unwrap();
        let err = std::thread::spawn(move || read(stderr));
        let out = read(child.stdout.take().unwrap());
        let err = err.join().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(23), "{}", String::from_utf8_lossy(&err));
        assert_eq!(out, vec![b'x'; 131072]);
        assert_eq!(err, vec![b'y'; 131073]);
    }

    #[test]
    fn only_stdio_survives_even_an_inheritable_parent_fd() {
        let file = File::open("/dev/null").unwrap();
        // F_DUPFD intentionally creates an inheritable descriptor.
        let raw = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 64) };
        assert!(raw >= 64);
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }, 0);
        let script = r#"
import errno, os, sys
for fd in range(3, int(sys.argv[1]) + 1):
    try:
        os.fstat(fd)
    except OSError as e:
        assert e.errno == errno.EBADF, e
    else:
        raise AssertionError(('inherited fd', fd))
"#;
        let raw = raw.to_string();
        check_output(spawn_detached("/usr/bin/python3", ["-I", "-S", "-c", script, &raw], None, Piped, Piped).unwrap());
    }

    #[test]
    fn timeout_kills_the_group_and_reaps_once() {
        // The descendant retains the pipe after the leader exits if only the
        // leader is killed. A short read timeout detects that regression.
        let mut child = spawn_detached("sh", ["-c", "/bin/sleep 5 & echo $$; wait"], None, Piped, Null).unwrap();
        let mut pipe = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        pipe.read_line(&mut ready).unwrap();
        let pid: libc::pid_t = ready.trim().parse().unwrap();
        assert!(child.try_wait().unwrap().is_none());

        let (sent, done) = std::sync::mpsc::channel();
        let drain = std::thread::spawn(move || sent.send(io::copy(&mut pipe, &mut io::sink())).unwrap());
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
        assert_eq!(done.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(), 0);
        drain.join().unwrap();
        assert_eq!(child.try_wait().unwrap(), Some(status));
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap(), status);
    }

    #[test]
    fn searches_path_supports_absolute_paths_and_rejects_nuls() {
        let mut shell = spawn_detached("sh", ["-c", "exit 37"], None, Null, Null).unwrap();
        let status = loop {
            if let Some(status) = shell.try_wait().unwrap() { break status; }
            std::thread::yield_now();
        };
        assert_eq!(status.code(), Some(37));
        assert_eq!(shell.wait().unwrap(), status);
        shell.kill().unwrap();
        assert!(spawn_detached("/usr/bin/true", [] as [&str; 0], None, Null, Null).unwrap().wait().unwrap().success());
        for (program, arg, cwd) in [
            ("sh", "invalid\0arg", None),
            ("invalid\0program", "", None),
            ("sh", "", Some(Path::new("invalid\0dir"))),
        ] {
            assert_eq!(spawn_detached(program, [arg], cwd, Null, Null).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn restores_default_sigpipe() {
        let mut child = spawn_detached("/bin/sh", ["-c", "kill -PIPE $$; exit 47"], None, Null, Null).unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGPIPE));
    }

    #[test]
    fn concurrent_spawns_keep_their_own_pipes() {
        const COUNT: usize = 20;
        let start = std::sync::Barrier::new(COUNT);
        std::thread::scope(|scope| {
            for i in 0..COUNT {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let value = i.to_string();
                    let child = spawn_detached("sh", ["-c", "printf '%s' \"$0\"", &value], None, Piped, Piped).unwrap();
                    assert_eq!(check_output(child), value.as_bytes());
                });
            }
        });
    }

    #[test]
    fn closed_standard_fds_and_non_utf8_environment() {
        const MARKER: &str = "HERDR_TEST_SPAWN_RAW_ENV";
        let raw = OsStr::from_bytes(b"non-utf8=\xff");
        if std::env::var_os(MARKER).as_deref() != Some(raw) {
            // Closing fds 0..2 and changing env in the parallel test harness
            // would affect other tests. Do both only in a private subprocess.
            let test = "spawn::tests::closed_standard_fds_and_non_utf8_environment";
            let output = Command::new(std::env::current_exe().unwrap()).args(["--exact", test]).env(MARKER, raw).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let saved = [0, 1, 2].map(|fd| {
            let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
            assert!(raw >= 3);
            unsafe { OwnedFd::from_raw_fd(raw) }
        });
        for fd in 0..=2 { assert_eq!(unsafe { libc::close(fd) }, 0); }
        let child = spawn_detached("/bin/sh", ["-c", "printf %s \"$HERDR_TEST_SPAWN_RAW_ENV\"; printf err >&2"], None, Piped, Piped);
        for (fd, saved) in saved.iter().enumerate() {
            assert_eq!(unsafe { libc::dup2(saved.as_raw_fd(), fd as i32) }, fd as i32);
        }
        let mut child = child.unwrap();
        for pipe in [&child.stdout, &child.stderr] {
            let fd = pipe.as_ref().unwrap().as_raw_fd();
            assert!(fd > 2);
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, libc::FD_CLOEXEC);
        }
        assert_eq!(read(child.stdout.take().unwrap()), raw.as_bytes());
        assert_eq!(read(child.stderr.take().unwrap()), b"err");
        assert!(child.wait().unwrap().success());
    }
}
