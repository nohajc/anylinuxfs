use std::{
    cell::Cell,
    collections::HashSet,
    error::Error,
    fs::{File, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    marker::PhantomData,
    mem::ManuallyDrop,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::PermissionsExt,
    },
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
#[cfg(target_os = "macos")]
use std::{ffi::c_void, ptr::null};

use anyhow::Context;
use bstr::{BStr, BString, ByteSlice, ByteVec};
use common_utils::{
    host_println,
    log::{self, Prefix},
    prefix_eprintln, prefix_print, prefix_println, safe_print,
};
use nix::{
    sys::signal::Signal,
    unistd::{Uid, User},
};
#[cfg(target_os = "macos")]
use objc2_core_foundation::{
    CFCopyTypeIDDescription, CFDictionary, CFGetTypeID, CFRetained, CFString, CFType,
};
use signal_hook::{consts::TERM_SIGNALS, iterator::Signals};

use crate::pubsub::{PubSub, Subscription};

#[derive(Debug)]
pub struct StatusError {
    pub msg: String,
    pub status: libc::c_int,
}

impl StatusError {
    pub fn new(msg: &str, status: libc::c_int) -> Self {
        Self {
            msg: msg.to_owned(),
            status,
        }
    }
}

impl Error for StatusError {}

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.msg, self.status)
    }
}

pub fn start_signal_publisher() -> anyhow::Result<PubSub<libc::c_int>> {
    let hub = PubSub::new();
    let mut signals = Signals::new(TERM_SIGNALS).context("failed to register signals")?;
    _ = thread::spawn({
        let hub = hub.clone();
        move || {
            for signal in signals.forever() {
                host_println!(
                    "Received signal {}",
                    Signal::try_from(signal)
                        .map(|s| s.to_string())
                        .unwrap_or("<unknown>".to_owned())
                );
                hub.publish(signal);
            }
        }
    });

    Ok(hub)
}

pub struct CommFd {
    fd: libc::c_int,
}
pub struct PtyFd {
    master_fd: libc::c_int,
}
pub struct PipeOutFds {
    out_fd: libc::c_int,
    err_fd: libc::c_int,
}

pub struct PipeInFd {
    in_fd: libc::c_int,
}

pub trait HasCommFd {
    fn comm_fd(&self) -> libc::c_int;
}

impl HasCommFd for CommFd {
    fn comm_fd(&self) -> libc::c_int {
        self.fd
    }
}

pub trait HasPtyFd {
    fn master_fd(&self) -> libc::c_int;
}

impl HasPtyFd for PtyFd {
    fn master_fd(&self) -> libc::c_int {
        self.master_fd
    }
}

pub trait HasPipeOutFds {
    fn out_fd(&self) -> libc::c_int;
    fn err_fd(&self) -> libc::c_int;
}

impl HasPipeOutFds for PipeOutFds {
    fn out_fd(&self) -> libc::c_int {
        self.out_fd
    }
    fn err_fd(&self) -> libc::c_int {
        self.err_fd
    }
}

pub trait HasPipeInFd {
    fn in_fd(&self) -> libc::c_int;
}

impl HasPipeInFd for PipeInFd {
    fn in_fd(&self) -> libc::c_int {
        self.in_fd
    }
}

pub struct ForkOutput<O, I = (), C = ()> {
    pub pid: libc::pid_t,
    pub out_fds: O,
    pub in_fds: I,
    pub ctrl_fds: C,
    redirect_action: Option<Box<dyn FnOnce() -> anyhow::Result<()>>>,
}

impl<O, I, C> ForkOutput<O, I, C> {
    pub fn redirect(&mut self) -> anyhow::Result<()> {
        if let Some(redirect_fn) = self.redirect_action.take() {
            redirect_fn()?;
        }
        Ok(())
    }
}

impl<O, I> HasCommFd for ForkOutput<O, I, CommFd> {
    fn comm_fd(&self) -> libc::c_int {
        self.ctrl_fds.comm_fd()
    }
}

impl<I, C> HasPtyFd for ForkOutput<PtyFd, I, C> {
    fn master_fd(&self) -> libc::c_int {
        self.out_fds.master_fd()
    }
}

impl<I, C> HasPipeOutFds for ForkOutput<PipeOutFds, I, C> {
    fn out_fd(&self) -> libc::c_int {
        self.out_fds.out_fd()
    }
    fn err_fd(&self) -> libc::c_int {
        self.out_fds.err_fd()
    }
}

impl<O, C> HasPipeInFd for ForkOutput<O, PipeInFd, C> {
    fn in_fd(&self) -> libc::c_int {
        self.in_fds.in_fd()
    }
}

#[allow(unused)]
pub enum OutputAction {
    RedirectNow,
    RedirectLater,
}

pub fn fork_with_pty_output(out_action: OutputAction) -> anyhow::Result<ForkOutput<PtyFd>> {
    let mut master_fd: libc::c_int = 0;
    let mut slave_fd: libc::c_int = 0;

    // let (child_in_read_fd, child_in_write_fd) = new_pipe()?;

    // Create a new pseudo-terminal
    let mut winp: libc::winsize = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let res = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut winp,
        )
    };
    if res < 0 {
        return Err(io::Error::last_os_error()).context("Failed to create pseudo-terminal");
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error()).context("Failed to fork process");
    } else if pid == 0 {
        // Child process

        // Close the write end of the pipe
        // let res = unsafe { libc::close(child_in_write_fd) };
        // if res < 0 {
        //     return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        // }

        // Close the master end of the pty
        let res = unsafe { libc::close(master_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close master end of pty");
        }

        let redirect_fn = move || -> anyhow::Result<()> {
            // Redirect stdout and stderr to the slave end of the pty
            let res = unsafe { libc::dup2(slave_fd, libc::STDOUT_FILENO) };
            if res < 0 {
                return Err(io::Error::last_os_error()).context("Failed to redirect stdout to pty");
            }
            let res = unsafe { libc::dup2(slave_fd, libc::STDERR_FILENO) };
            if res < 0 {
                return Err(io::Error::last_os_error()).context("Failed to redirect stderr to pty");
            }

            // Redirect stdin to the slave end of the pty
            let res = unsafe { libc::dup2(slave_fd, libc::STDIN_FILENO) };
            if res < 0 {
                return Err(io::Error::last_os_error()).context("Failed to redirect stdin to pty");
            }

            // Close the slave end of the pty
            let res = unsafe { libc::close(slave_fd) };
            if res < 0 {
                return Err(io::Error::last_os_error()).context("Failed to close slave end of pty");
            }

            // // Redirect stdin to the read end of the pipe
            // // (we need this initially for interacting with cryptsetup while augmenting the prompts)
            // let res = unsafe { libc::dup2(child_in_read_fd, libc::STDIN_FILENO) };
            // if res < 0 {
            //     return Err(io::Error::last_os_error()).context("Failed to redirect stdin");
            // }

            // // Close the read end of the pipe
            // let res = unsafe { libc::close(child_in_read_fd) };
            // if res < 0 {
            //     return Err(io::Error::last_os_error()).context("Failed to close read end of pipe");
            // }

            Ok(())
        };

        let redirect_action = match out_action {
            OutputAction::RedirectNow => {
                redirect_fn()?;
                None
            }
            OutputAction::RedirectLater => {
                Some(Box::new(redirect_fn) as Box<dyn FnOnce() -> anyhow::Result<()>>)
            }
        };

        Ok(ForkOutput {
            pid,
            out_fds: PtyFd { master_fd: -1 },
            // in_fds: PipeInFd {
            //     in_fd: child_in_write_fd,
            // },
            in_fds: (),
            ctrl_fds: (),
            redirect_action,
        })
    } else {
        // Parent process

        // Close the slave end of the pty
        let res = unsafe { libc::close(slave_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close slave end of pty");
        }

        Ok(ForkOutput {
            pid,
            out_fds: PtyFd { master_fd },
            // in_fds: PipeInFd {
            //     in_fd: child_in_read_fd,
            // },
            in_fds: (),
            ctrl_fds: (),
            redirect_action: None,
        })
    }
}

pub fn new_pipe() -> anyhow::Result<(libc::c_int, libc::c_int)> {
    let mut fds: [libc::c_int; 2] = [0; 2];
    let res = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if res < 0 {
        return Err(io::Error::last_os_error()).context("Failed to create pipe");
    }
    Ok((fds[0], fds[1]))
}

pub fn fork_with_piped_output() -> anyhow::Result<ForkOutput<PipeOutFds, PipeInFd>> {
    let (child_out_read_fd, child_out_write_fd) = new_pipe()?;
    let (child_err_read_fd, child_err_write_fd) = new_pipe()?;
    let (child_in_read_fd, child_in_write_fd) = new_pipe()?;

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error()).context("Failed to fork process");
    } else if pid == 0 {
        // Child process

        // Close the write end of the pipe
        let res = unsafe { libc::close(child_in_write_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        }

        // Close the read end of the pipe
        let res = unsafe { libc::close(child_out_read_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close read end of pipe");
        }
        let res = unsafe { libc::close(child_err_read_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close read end of pipe");
        }

        // Redirect stdin to the read end of the pipe
        let res = unsafe { libc::dup2(child_in_read_fd, libc::STDIN_FILENO) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to redirect stdin");
        }

        // Close the read end of the pipe
        let res = unsafe { libc::close(child_in_read_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close read end of pipe");
        }

        // Redirect stdout and stderr to the write end of each pipe
        let res = unsafe { libc::dup2(child_out_write_fd, libc::STDOUT_FILENO) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to redirect stdout");
        }
        let res = unsafe { libc::dup2(child_err_write_fd, libc::STDERR_FILENO) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to redirect stderr");
        }

        // Close the write end of the pipe
        let res = unsafe { libc::close(child_out_write_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        }
        let res = unsafe { libc::close(child_err_write_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        }
    } else {
        // Parent process

        // Close the read end of the pipe
        let res = unsafe { libc::close(child_in_read_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close read end of pipe");
        }

        // Close the write end of the pipe
        let res = unsafe { libc::close(child_out_write_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        }
        let res = unsafe { libc::close(child_err_write_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        }
    }

    Ok(ForkOutput {
        pid,
        out_fds: PipeOutFds {
            out_fd: child_out_read_fd,
            err_fd: child_err_read_fd,
        },
        in_fds: PipeInFd {
            in_fd: child_in_write_fd,
        },
        ctrl_fds: (),
        redirect_action: None,
    })
}

// pipe_fd contains the read end of the pipe in the parent
// and the write end of the pipe in the child process
pub fn fork_with_comm_pipe() -> anyhow::Result<ForkOutput<(), (), CommFd>> {
    let (parent_read_fd, child_write_fd) = new_pipe()?;

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error()).context("Failed to fork process");
    } else if pid == 0 {
        // Child process

        // Close the read end of the pipe
        let res = unsafe { libc::close(parent_read_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close read end of pipe");
        }

        Ok(ForkOutput {
            pid,
            out_fds: (),
            in_fds: (),
            ctrl_fds: CommFd { fd: child_write_fd },
            redirect_action: None,
        })
    } else {
        // Parent process

        // Close the write end of the pipe
        let res = unsafe { libc::close(child_write_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close write end of pipe");
        }

        Ok(ForkOutput {
            pid,
            out_fds: (),
            in_fds: (),
            ctrl_fds: CommFd { fd: parent_read_fd },
            redirect_action: None,
        })
    }
}

pub fn redirect_to_null(fd: libc::c_int) -> anyhow::Result<()> {
    let dev_null_fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    if dev_null_fd < 0 {
        return Err(io::Error::last_os_error()).context("Failed to open /dev/null");
    }
    let res = unsafe { libc::dup2(dev_null_fd, fd) };
    if res < 0 {
        return Err(io::Error::last_os_error()).context("Failed to redirect fd to /dev/null");
    }
    if dev_null_fd != fd {
        let res = unsafe { libc::close(dev_null_fd) };
        if res < 0 {
            return Err(io::Error::last_os_error()).context("Failed to close /dev/null fd");
        }
    }

    Ok(())
}

pub fn redirect_stdio_to_null() -> anyhow::Result<()> {
    redirect_to_null(libc::STDIN_FILENO).context("Failed to redirect stdin to /dev/null")?;
    redirect_to_null(libc::STDOUT_FILENO).context("Failed to redirect stdout to /dev/null")?;
    redirect_to_null(libc::STDERR_FILENO).context("Failed to redirect stderr to /dev/null")?;
    Ok(())
}

pub unsafe fn write_to_pipe(pipe_fd: libc::c_int, data: &[u8]) -> anyhow::Result<()> {
    let mut f = ManuallyDrop::new(unsafe { File::from_raw_fd(pipe_fd) });
    f.write_all(data).context("Failed to write to pipe")?;
    Ok(())
}

#[derive(Copy, Clone, PartialEq)]
pub enum FlockKind {
    Shared,
    Exclusive,
}

impl FlockKind {
    fn flag(self) -> libc::c_int {
        match self {
            FlockKind::Shared => libc::LOCK_SH,
            FlockKind::Exclusive => libc::LOCK_EX,
        }
    }
}

pub struct LockFile(File);

impl LockFile {
    pub fn new(file_path: impl AsRef<Path>) -> anyhow::Result<Self> {
        // Try to open an existing lock file first, without O_CREAT/O_TRUNC.
        // On Linux with fs.protected_regular = 2 (Debian default), opening
        // a regular file with O_CREAT in /tmp (sticky+world-writable) is
        // denied unless the file owner matches the directory owner — which
        // breaks `sudo anylinuxfs` after a non-sudo run created the lock as
        // the invoker, and vice versa. Plain O_RDWR is exempt from that
        // check, so we use it for the common case where the file already
        // exists. There's no content to truncate anyway; the file is used
        // only for flock().
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file_path);
        let file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let f = File::create(&file_path).context("Failed to create lock file")?;
                f.set_permissions(Permissions::from_mode(0o666))
                    .context("Failed to set file lock permissions")?;
                f
            }
            Err(e) => return Err(e).context("Failed to open lock file"),
        };

        Ok(Self(file))
    }

    /// Acquire a flock on this file, returning a [`FlockGuard`] that reverts to
    /// the unlocked state when dropped.  Takes `&mut self` so the borrow
    /// checker prevents a second guard from being created while the first is
    /// alive, enforcing LIFO nesting without any runtime bookkeeping.
    pub fn acquire_lock(&mut self, kind: FlockKind) -> anyhow::Result<FlockGuard<'_>> {
        flock_nb(
            self.0.as_raw_fd(),
            kind.flag(),
            "another instance is already running",
        )?;
        Ok(FlockGuard {
            raw_fd: self.0.as_raw_fd(),
            current_kind: kind,
            revert_flag: Some(libc::LOCK_UN), // was unlocked; release entirely on drop
            _lifetime: PhantomData,
        })
    }
}

impl AsRawFd for LockFile {
    fn as_raw_fd(&self) -> libc::c_int {
        self.0.as_raw_fd()
    }
}

/// RAII guard returned by [`LockFile::acquire_lock`] and [`FlockGuard::upgrade`].
///
/// On drop it reverts the flock to the state that existed before the
/// acquisition (unlock or downgrade to shared).  The `PhantomData<&'a mut ()>`
/// ties the guard's lifetime to its lender so the borrow checker enforces LIFO
/// ordering — an inner guard must be dropped before its outer guard.
#[must_use]
pub struct FlockGuard<'a> {
    raw_fd: libc::c_int,
    current_kind: FlockKind,
    /// `Some(flag)` → call `flock(flag)` on drop; `None` → no-op.
    revert_flag: Option<libc::c_int>,
    _lifetime: PhantomData<&'a mut ()>,
}

impl<'a> FlockGuard<'a> {
    /// Upgrade the held lock to exclusive.
    ///
    /// If the lock is already exclusive the returned inner guard is a no-op:
    /// neither the flock call nor the drop performs any syscall.  Otherwise
    /// the lock is upgraded to `LOCK_EX` and the returned guard reverts it
    /// back to `LOCK_SH` when dropped.
    pub fn upgrade(&mut self) -> anyhow::Result<FlockGuard<'_>> {
        if self.current_kind == FlockKind::Exclusive {
            // Already EX — no-op inner guard.
            return Ok(FlockGuard {
                raw_fd: self.raw_fd,
                current_kind: FlockKind::Exclusive,
                revert_flag: None,
                _lifetime: PhantomData,
            });
        }
        // Upgrade SH → EX.
        flock_nb(
            self.raw_fd,
            FlockKind::Exclusive.flag(),
            "another instance is already running",
        )?;
        Ok(FlockGuard {
            raw_fd: self.raw_fd,
            current_kind: FlockKind::Exclusive,
            revert_flag: Some(libc::LOCK_SH | libc::LOCK_NB), // revert to SH on drop
            _lifetime: PhantomData,
        })
    }
}

impl Drop for FlockGuard<'_> {
    fn drop(&mut self) {
        if let Some(flag) = self.revert_flag {
            unsafe { libc::flock(self.raw_fd, flag) };
        }
    }
}

fn flock_nb(raw_fd: libc::c_int, flag: libc::c_int, err_msg: &str) -> anyhow::Result<()> {
    let res = unsafe { libc::flock(raw_fd, flag | libc::LOCK_NB) };
    if res != 0 {
        Err(io::Error::new(io::ErrorKind::AlreadyExists, err_msg).into())
    } else {
        Ok(())
    }
}

fn acquire_lock(file: &impl AsRawFd, lock_kind: FlockKind, err_msg: &str) -> anyhow::Result<()> {
    flock_nb(file.as_raw_fd(), lock_kind.flag(), err_msg)
}

pub trait AcquireLock: Sized {
    fn acquire_lock(self, lock_kind: FlockKind) -> anyhow::Result<Self>;
}

impl AcquireLock for File {
    fn acquire_lock(self, lock_kind: FlockKind) -> anyhow::Result<File> {
        acquire_lock(&self, lock_kind, "file already locked")?;
        Ok(self)
    }
}

#[cfg(target_os = "macos")]
pub unsafe fn cfdict_get_value<'a, T>(dict: &'a CFDictionary, key: &str) -> Option<&'a T> {
    let key = CFString::from_str(key);
    let key_ptr: *const CFString = unsafe { CFRetained::as_ptr(&key).as_ref() };
    let mut value_ptr: *const c_void = null();
    let key_found = unsafe { dict.value_if_present(key_ptr as *const c_void, &mut value_ptr) };

    if !key_found {
        return None;
    }
    unsafe { (value_ptr as *const T).as_ref() }
}

#[cfg(target_os = "macos")]
#[allow(unused)]
pub fn inspect_cf_dictionary_values(dict: &CFDictionary) {
    let count = dict.count() as usize;
    let mut keys: Vec<*const c_void> = vec![null(); count];
    let mut values: Vec<*const c_void> = vec![null(); count];

    unsafe { dict.keys_and_values(keys.as_mut_ptr(), values.as_mut_ptr()) };

    for i in 0..count {
        let value = values[i] as *const CFType;
        let type_id = unsafe { CFGetTypeID(value.as_ref()) };
        let type_name = CFCopyTypeIDDescription(type_id).unwrap();
        let key_str = keys[i] as *const CFString;

        host_println!(
            "Key: {}, Type: {}",
            unsafe { key_str.as_ref().unwrap() },
            &type_name,
        );
    }
}

// pub trait ToPtrVec {
//     fn to_ptr_vec(self) -> Vec<*const libc::c_char>;
// }

// impl ToPtrVec for &[CString] {
//     fn to_ptr_vec(self) -> Vec<*const libc::c_char> {
//         self.iter()
//             .map(|s| s.as_ptr())
//             .chain([std::ptr::null()])
//             .collect()
//     }
// }

// pub trait ToCStringVec {
//     fn to_cstring_vec(self) -> Vec<CString>;
// }

// impl ToCStringVec for &[String] {
//     fn to_cstring_vec(self) -> Vec<CString> {
//         self.iter()
//             .map(|s| CString::new(s.as_str()).unwrap())
//             .collect()
//     }
// }

// impl ToCStringVec for &[BString] {
//     fn to_cstring_vec(self) -> Vec<CString> {
//         self.iter()
//             .map(|s| CString::new(s.as_slice()).unwrap())
//             .collect()
//     }
// }

pub fn find_env_vars(expression: impl AsRef<BStr>) -> HashSet<BString> {
    let mut vars = HashSet::new();
    let mut in_var = false;
    let mut in_braces = false;
    let mut var_name = BString::default();

    let mut last_char = '^';
    for c in expression.as_ref().chars() {
        match (in_var, in_braces, c) {
            // When we're in a variable with braces and encounter closing brace
            (true, true, '}') => {
                if !var_name.is_empty() {
                    vars.insert(var_name.clone());
                    var_name.clear();
                }
                in_var = false;
                in_braces = false;
            }
            // When we're in a variable with braces and encounter valid identifier chars
            (true, true, c) if c.is_alphanumeric() || c == '_' => {
                var_name.push_char(c);
            }
            // When we're in a variable with braces but encounter invalid chars (error case)
            (true, true, _) => {
                // Invalid character inside ${}, ignore and reset
                var_name.clear();
                in_var = false;
                in_braces = false;
            }
            // When we're in a variable without braces and encounter another $
            (true, false, '$') => {
                if !var_name.is_empty() {
                    vars.insert(var_name.clone());
                    var_name.clear();
                }
            }
            // When we're in a variable without braces and encounter opening brace (only if var_name is empty)
            (true, false, '{') if var_name.is_empty() => {
                in_braces = true;
            }
            // When we're in a variable without braces and encounter valid identifier chars
            (true, false, c) if c.is_alphanumeric() || c == '_' => {
                var_name.push_char(c);
            }
            // When we're in a variable without braces and encounter invalid chars
            (true, false, _) => {
                if !var_name.is_empty() {
                    vars.insert(var_name.clone());
                    var_name.clear();
                }
                in_var = false;
            }
            // When we're not in a variable and encounter $ (start of variable)
            (false, false, '$') => {
                if last_char != '\\' {
                    in_var = true;
                }
            }
            // When we're not in a variable and encounter any other char, ignore
            (false, false, _) => {}
            // Invalid state: not in variable but in_braces is true (should never happen)
            (false, true, _) => {
                // Reset to safe state
                in_braces = false;
            }
        }
        last_char = c;
    }

    // Handle case where expression ends while we're in a variable (only for non-braced vars)
    if in_var && !in_braces && !var_name.is_empty() {
        vars.insert(var_name);
    }

    vars
}

pub fn user_name_from_uid(uid: libc::uid_t) -> Option<String> {
    User::from_uid(Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.name)
}

pub fn home_dir_from_uid(uid: libc::uid_t) -> Option<PathBuf> {
    User::from_uid(Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.dir)
}

/// A buffered reader that immediately outputs characters as they arrive
/// while also providing line-based reading for pattern matching
pub struct PassthroughBufReader<R> {
    inner: R,
    buffer: Vec<u8>,
    pos: usize,
    cap: usize,
    suppress_current_line: bool,
    pending_output: String, // Buffer for chunks we haven't output yet
    first_chunk: bool,      // Track if this is the first chunk on a new line
    guest_prefix: Prefix,
}

impl<R: Read> PassthroughBufReader<R> {
    pub fn new(inner: R, guest_prefix: Prefix) -> Self {
        Self {
            inner,
            buffer: vec![0; 8192],
            pos: 0,
            cap: 0,
            suppress_current_line: false,
            pending_output: String::new(),
            first_chunk: true,
            guest_prefix,
        }
    }

    fn select_prefix(&self, first_chunk: bool) -> Option<Prefix> {
        if first_chunk {
            Some(self.guest_prefix)
        } else {
            None
        }
    }

    pub fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        let mut total_read = 0;
        line.clear();

        loop {
            // If we need more data, read it
            if self.pos >= self.cap {
                self.pos = 0;
                self.cap = self.inner.read(&mut self.buffer)?;
                if self.cap == 0 {
                    // EOF - output any pending content
                    if !self.pending_output.is_empty() {
                        let prefix = self.select_prefix(self.first_chunk);
                        prefix_print!(prefix, "{}", self.pending_output);
                        self.first_chunk = false;
                        io::stdout().flush().unwrap_or(());
                        self.pending_output.clear();
                    }
                    return Ok(total_read);
                }
            }

            // Process characters in the buffer
            let start_pos = self.pos;
            let mut found_newline = false;
            let mut newline_pos = self.pos;

            // Look for newline in current buffer
            for i in self.pos..self.cap {
                if self.buffer[i] == b'\n' {
                    found_newline = true;
                    newline_pos = i;
                    break;
                }
            }

            let end_pos = if found_newline {
                newline_pos + 1 // Include the newline
            } else {
                self.cap
            };

            // Convert to string and add to line
            let chunk = std::str::from_utf8(&self.buffer[start_pos..end_pos])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            line.push_str(chunk);
            total_read += end_pos - start_pos;

            // Check if we should suppress this line
            if !self.suppress_current_line {
                if line.starts_with("<anylinuxfs-") {
                    // This is a control message - suppress everything we've seen so far
                    self.suppress_current_line = true;
                    self.pending_output.clear(); // Discard any pending output
                } else if "<anylinuxfs-".starts_with(line.as_str()) {
                    // Still a potential prefix - buffer this chunk
                    self.pending_output.push_str(chunk);
                } else {
                    // This line can never be a control message - output everything
                    if !self.pending_output.is_empty() {
                        let prefix = self.select_prefix(self.first_chunk);
                        prefix_print!(prefix, "{}", self.pending_output);
                        self.first_chunk = false;
                        self.pending_output.clear();
                    }

                    let prefix = self.select_prefix(self.first_chunk);
                    prefix_print!(prefix, "{}", chunk);
                    self.first_chunk = false;
                    io::stdout().flush().unwrap_or(());
                }
            }

            self.pos = end_pos;

            if found_newline {
                // End of line - output any remaining pending content if not suppressed
                if !self.suppress_current_line && !self.pending_output.is_empty() {
                    let prefix = self.select_prefix(self.first_chunk);
                    prefix_print!(prefix, "{}", self.pending_output);
                    self.first_chunk = false;
                    io::stdout().flush().unwrap_or(());
                }

                // Reset for the next line
                self.suppress_current_line = false;
                self.pending_output.clear();
                self.first_chunk = true;

                // move cursor to the beginning of new line (in case of raw mode)
                _ = safe_print!("\r");

                return Ok(total_read);
            }

            // If buffer is exhausted but no newline found, continue reading
        }
    }
}

static ORIGINAL_TERMIOS: OnceLock<libc::termios> = OnceLock::new();
static RAW_MODE_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn is_stdin_tty() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

pub fn enable_raw_mode() -> anyhow::Result<()> {
    if RAW_MODE_ENABLED.load(Ordering::Relaxed) {
        return Ok(()); // already enabled
    }

    // Only enable raw mode if stdin is a TTY
    if !is_stdin_tty() {
        // host_println!("Stdin is not a TTY, skipping raw mode");
        return Ok(());
    }

    let fd = libc::STDIN_FILENO;
    // Fetch current attributes
    let mut termios = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            return Err(io::Error::last_os_error()).context("tcgetattr failed");
        }
        t
    };

    // Store original once (first call)
    let _ = ORIGINAL_TERMIOS.set(termios); // ignore error if already set

    unsafe { libc::cfmakeraw(&mut termios) };
    // Set new attributes
    if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &termios) } != 0 {
        return Err(io::Error::last_os_error()).context("tcsetattr failed");
    }

    RAW_MODE_ENABLED.store(true, Ordering::Relaxed);
    // host_println!("Enabled terminal raw mode");
    Ok(())
}

pub fn disable_raw_mode() -> anyhow::Result<()> {
    if !RAW_MODE_ENABLED.swap(false, Ordering::Relaxed) {
        return Ok(()); // already disabled
    }

    // Only restore terminal if stdin is still a TTY
    if !is_stdin_tty() {
        return Ok(());
    }

    let fd = libc::STDIN_FILENO;
    // Restore original attributes
    if let Some(original) = ORIGINAL_TERMIOS.get() {
        if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, original) } != 0 {
            return Err(io::Error::last_os_error()).context("tcsetattr failed");
        }
    } else {
        anyhow::bail!("Original terminal attributes not set");
    }

    Ok(())
}

pub fn echo_child_output(hnd: &mut Child, log_prefix: Option<log::Prefix>) {
    let out = BufReader::new(hnd.stdout.take().unwrap());
    let err = BufReader::new(hnd.stderr.take().unwrap());

    let thread = thread::spawn(move || {
        for line in err.lines() {
            if let Ok(line) = line {
                prefix_println!(log_prefix, "{}", line);
            }
        }
    });

    for line in out.lines() {
        if let Ok(line) = line {
            prefix_eprintln!(log_prefix, "{}", line);
        }
    }

    thread.join().unwrap();
}

pub struct StdinForwarder {
    thread_hnd: Cell<Option<JoinHandle<anyhow::Result<()>>>>,
    close_tx: mpsc::Sender<()>,
    echo_newline: Arc<AtomicBool>,
}

impl StdinForwarder {
    pub fn new(in_fd: libc::c_int, signals: Subscription<libc::c_int>) -> anyhow::Result<Self> {
        let is_tty = is_stdin_tty();

        if is_tty {
            enable_raw_mode()?;
        }

        _ = thread::spawn(move || {
            for _ in signals {
                host_println!("Termination requested, sending ^C to microVM");
                unsafe {
                    _ = write_to_pipe(in_fd, b"\x03");
                }
                break;
            }
        });

        let echo_newline = Arc::new(AtomicBool::new(false));

        let (close_tx, close_rx) = mpsc::channel();
        let thread_hnd = Cell::new(Some(std::thread::spawn({
            let echo_newline = Arc::clone(&echo_newline);
            move || -> anyhow::Result<()> {
                if is_tty {
                    Self::run_tty_forwarding(in_fd, close_rx, &echo_newline)
                } else {
                    Self::run_pipe_forwarding(in_fd, close_rx)
                }
            }
        })));

        Ok(Self {
            thread_hnd,
            close_tx,
            echo_newline,
        })
    }

    /// TTY mode: poll stdin directly and forward interactive input to the VM.
    ///
    /// Uses `libc::poll` + `read` rather than `crossterm::event::poll` so that
    /// PTY hangup (`POLLHUP` / `EIO` / EOF) terminates the loop cleanly instead
    /// of spinning at 100% CPU inside crossterm's mio read loop.
    fn run_tty_forwarding(
        in_fd: libc::c_int,
        close_rx: mpsc::Receiver<()>,
        echo_newline: &AtomicBool,
    ) -> anyhow::Result<()> {
        Self::run_tty_forwarding_fd(libc::STDIN_FILENO, in_fd, close_rx, echo_newline)
    }

    fn run_tty_forwarding_fd(
        tty_fd: libc::c_int,
        in_fd: libc::c_int,
        close_rx: mpsc::Receiver<()>,
        echo_newline: &AtomicBool,
    ) -> anyhow::Result<()> {
        enum EscapeState {
            Normal,
            Esc,
            Csi,
            Ss3,
        }

        let mut esc_state = EscapeState::Normal;
        let mut buf = [0u8; 64];

        loop {
            if close_rx.try_recv().is_ok() {
                break;
            }

            let mut pfd = libc::pollfd {
                fd: tty_fd,
                events: libc::POLLIN,
                revents: 0,
            };

            let ret = unsafe { libc::poll(&mut pfd, 1, 50) };
            if ret < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err).context("poll failed on tty");
            }
            if ret == 0 {
                continue;
            }

            if pfd.revents & libc::POLLIN != 0 {
                let n =
                    unsafe { libc::read(tty_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    match err.kind() {
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                        _ => {
                            let _ = unsafe { write_to_pipe(in_fd, b"\x03") };
                            break;
                        }
                    }
                }
                if n == 0 {
                    let _ = unsafe { write_to_pipe(in_fd, b"\x03") };
                    break;
                }

                for &b in &buf[..n as usize] {
                    match esc_state {
                        EscapeState::Esc => {
                            if b == b'[' {
                                esc_state = EscapeState::Csi;
                                continue;
                            } else if b == b'O' {
                                esc_state = EscapeState::Ss3;
                                continue;
                            }
                            esc_state = EscapeState::Normal;
                        }
                        EscapeState::Csi => {
                            if (0x40..=0x7e).contains(&b) {
                                esc_state = EscapeState::Normal;
                            }
                            continue;
                        }
                        EscapeState::Ss3 => {
                            esc_state = EscapeState::Normal;
                            continue;
                        }
                        EscapeState::Normal => {}
                    }

                    match b {
                        0x1b => esc_state = EscapeState::Esc,
                        b'\r' | b'\n' => {
                            unsafe { write_to_pipe(in_fd, b"\n") }?;
                            if echo_newline.load(Ordering::Relaxed) {
                                _ = safe_print!("\r\n");
                            }
                        }
                        0x08 | 0x7f => unsafe {
                            write_to_pipe(in_fd, b"\x7f")?;
                        },
                        0x03 => unsafe {
                            write_to_pipe(in_fd, b"\x03")?;
                        },
                        0x04 => unsafe {
                            write_to_pipe(in_fd, b"\x04")?;
                        },
                        b if b >= 0x20 => unsafe {
                            write_to_pipe(in_fd, &[b])?;
                        },
                        _ => (),
                    }
                }
            } else if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                let _ = unsafe { write_to_pipe(in_fd, b"\x03") };
                break;
            }
        }
        Ok(())
    }

    /// Pipe mode: read from stdin directly and forward to VM.
    fn run_pipe_forwarding(in_fd: libc::c_int, close_rx: mpsc::Receiver<()>) -> anyhow::Result<()> {
        use std::io::{BufRead, BufReader, stdin};
        use std::sync::mpsc;

        let (stdin_tx, stdin_rx) = mpsc::channel();

        thread::spawn(move || {
            let mut reader = BufReader::new(stdin());
            let mut line = String::new();

            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = stdin_tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        if stdin_tx.send(Some(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = stdin_tx.send(None);
                        break;
                    }
                }
            }
        });

        loop {
            if let Ok(()) = close_rx.try_recv() {
                break;
            }

            match stdin_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(data)) => unsafe {
                    write_to_pipe(in_fd, data.as_bytes())?;
                },
                Ok(None) => {
                    unsafe {
                        write_to_pipe(in_fd, b"\x04")?;
                    }
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    pub fn stop(&self) -> anyhow::Result<()> {
        _ = self.close_tx.send(());
        let raw_res = disable_raw_mode();
        let join_res = if let Some(hnd) = self.thread_hnd.take() {
            match hnd.join() {
                Ok(res) => res,
                Err(_) => Err(anyhow::anyhow!("StdinForwarder thread panicked")),
            }
        } else {
            Ok(())
        };
        raw_res?;
        join_res
    }

    pub fn echo_newline(&self, enable: bool) {
        self.echo_newline.store(enable, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_env_vars_simple() {
        // Basic $VAR syntax
        assert_eq!(find_env_vars("$HOME"), HashSet::from(["HOME".into()]));
        assert_eq!(find_env_vars("$PATH"), HashSet::from(["PATH".into()]));
        assert_eq!(
            find_env_vars("$USER_NAME"),
            HashSet::from(["USER_NAME".into()])
        );
    }

    #[test]
    fn test_find_env_vars_braced() {
        // Basic ${VAR} syntax
        assert_eq!(find_env_vars("${HOME}"), HashSet::from(["HOME".into()]));
        assert_eq!(find_env_vars("${PATH}"), HashSet::from(["PATH".into()]));
        assert_eq!(
            find_env_vars("${USER_NAME}"),
            HashSet::from(["USER_NAME".into()])
        );
    }

    #[test]
    fn test_find_env_vars_mixed_syntax() {
        // Mix of both syntaxes
        assert_eq!(
            find_env_vars("$HOME and ${PATH}"),
            HashSet::from(["HOME".into(), "PATH".into()])
        );
        assert_eq!(
            find_env_vars("${USER}:$GROUP"),
            HashSet::from(["USER".into(), "GROUP".into()])
        );
    }

    #[test]
    fn test_find_env_vars_consecutive() {
        // Consecutive variables
        assert_eq!(
            find_env_vars("$A$B"),
            HashSet::from(["A".into(), "B".into()])
        );
        assert_eq!(
            find_env_vars("$HOME$PATH"),
            HashSet::from(["HOME".into(), "PATH".into()])
        );
        assert_eq!(
            find_env_vars("${A}${B}"),
            HashSet::from(["A".into(), "B".into()])
        );
        assert_eq!(
            find_env_vars("$A${B}$C"),
            HashSet::from(["A".into(), "B".into(), "C".into()])
        );
    }

    #[test]
    fn test_find_env_vars_with_text() {
        // Variables mixed with regular text
        assert_eq!(
            find_env_vars("prefix-$VAR-suffix"),
            HashSet::from(["VAR".into()])
        );
        assert_eq!(
            find_env_vars("path/to/$HOME/file"),
            HashSet::from(["HOME".into()])
        );

        assert_eq!(
            find_env_vars("${USER}_config.txt"),
            HashSet::from(["USER".into()])
        );
        assert_eq!(
            find_env_vars("start-$A-middle-$B-end"),
            HashSet::from(["A".into(), "B".into()])
        );
    }

    #[test]
    fn test_find_env_vars_empty_and_edge_cases() {
        // Empty string
        assert_eq!(find_env_vars(""), HashSet::new());

        // No variables
        assert_eq!(find_env_vars("just text"), HashSet::new());

        // Just dollar sign
        assert_eq!(find_env_vars("$"), HashSet::new());

        assert_eq!(find_env_vars("END$"), HashSet::new()); // $ at end with no var name

        // Empty braces
        assert_eq!(find_env_vars("${}"), HashSet::new());

        // Incomplete braced variable
        assert_eq!(find_env_vars("${INCOMPLETE"), HashSet::new());

        // Double dollar signs
        assert_eq!(find_env_vars("$$VAR"), HashSet::from(["VAR".into()]));
    }

    #[test]
    fn test_find_env_vars_invalid_chars() {
        // Variables with invalid characters (should stop at invalid char)
        assert_eq!(find_env_vars("$VAR-suffix"), HashSet::from(["VAR".into()]));
        assert_eq!(find_env_vars("$VAR.ext"), HashSet::from(["VAR".into()]));
        assert_eq!(find_env_vars("$VAR@domain"), HashSet::from(["VAR".into()]));

        // Braced variables should not include invalid chars
        assert_eq!(find_env_vars("${VAR-invalid}"), HashSet::new());
        assert_eq!(find_env_vars("${VAR.invalid}"), HashSet::new());
    }

    #[test]
    fn test_find_env_vars_underscores_and_numbers() {
        // Valid identifier characters
        assert_eq!(find_env_vars("$VAR_123"), HashSet::from(["VAR_123".into()]));
        assert_eq!(
            find_env_vars("$_PRIVATE"),
            HashSet::from(["_PRIVATE".into()])
        );
        assert_eq!(
            find_env_vars("${VAR_123}"),
            HashSet::from(["VAR_123".into()])
        );
        assert_eq!(
            find_env_vars("${_PRIVATE}"),
            HashSet::from(["_PRIVATE".into()])
        );
    }

    #[test]
    fn test_find_env_vars_duplicates() {
        // Duplicate variables should now be deduplicated automatically
        assert_eq!(
            find_env_vars("$HOME and $HOME"),
            HashSet::from(["HOME".into()])
        );
        assert_eq!(
            find_env_vars("${PATH}:$PATH"),
            HashSet::from(["PATH".into()])
        );
    }

    #[test]
    fn test_find_env_vars_complex_expressions() {
        // More complex real-world examples
        assert_eq!(
            find_env_vars("export PATH=$HOME/bin:$PATH"),
            HashSet::from(["HOME".into(), "PATH".into()])
        );
        assert_eq!(
            find_env_vars("${PREFIX}/bin:${HOME}/.local/bin:$PATH"),
            HashSet::from(["PREFIX".into(), "HOME".into(), "PATH".into()])
        );
        assert_eq!(
            find_env_vars("echo \"User: $USER, Home: ${HOME}, Shell: $SHELL\""),
            HashSet::from(["USER".into(), "HOME".into(), "SHELL".into()])
        );
    }

    #[test]
    fn test_find_env_vars_escaped() {
        // Basic escaping
        assert_eq!(find_env_vars("\\$VAR"), HashSet::new());
        assert_eq!(
            find_env_vars("$VAR\\$NOT_VAR"),
            HashSet::from(["VAR".into()])
        );

        // Multiple escaped variables
        assert_eq!(find_env_vars("\\$A \\$B \\$C"), HashSet::new());

        // Mix of escaped and unescaped
        assert_eq!(
            find_env_vars("$REAL \\$FAKE $ANOTHER"),
            HashSet::from(["REAL".into(), "ANOTHER".into()])
        );

        // Escaped braced variables should also work
        assert_eq!(find_env_vars("\\${VAR}"), HashSet::new());
        assert_eq!(
            find_env_vars("${REAL} \\${FAKE}"),
            HashSet::from(["REAL".into()])
        );
    }

    #[test]
    fn test_tty_forwarding_exits_on_pty_hangup() {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "openpty failed"
        );

        let mut pipe_fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let (out_read_fd, out_write_fd) = (pipe_fds[0], pipe_fds[1]);

        let (_close_tx, close_rx) = mpsc::channel();
        let echo_newline = Arc::new(AtomicBool::new(false));
        let echo_clone = Arc::clone(&echo_newline);

        let handle = thread::spawn(move || {
            StdinForwarder::run_tty_forwarding_fd(slave_fd, out_write_fd, close_rx, &echo_clone)
        });

        // Close master end of PTY to trigger hangup (POLLHUP / EOF / EIO)
        unsafe { libc::close(master_fd) };

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = done_tx.send(handle.join());
        });

        let res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("run_tty_forwarding_fd hung after PTY master closed");
        res.expect("thread panicked")
            .expect("run_tty_forwarding_fd returned error");

        unsafe {
            libc::close(out_write_fd);
            libc::close(slave_fd);
        }

        let mut forwarded = Vec::new();
        let mut reader = unsafe { File::from_raw_fd(out_read_fd) };
        reader.read_to_end(&mut forwarded).unwrap();
        assert_eq!(forwarded, b"\x03");
    }

    #[test]
    fn test_tty_forwarding_bytes_and_escape_filtering() {
        let mut in_pipe = [-1; 2];
        let mut out_pipe = [-1; 2];
        assert_eq!(unsafe { libc::pipe(in_pipe.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::pipe(out_pipe.as_mut_ptr()) }, 0);
        let (tty_read_fd, tty_write_fd) = (in_pipe[0], in_pipe[1]);
        let (out_read_fd, out_write_fd) = (out_pipe[0], out_pipe[1]);

        let (close_tx, close_rx) = mpsc::channel();
        let echo_newline = Arc::new(AtomicBool::new(false));
        let echo_clone = Arc::clone(&echo_newline);

        let handle = thread::spawn(move || {
            StdinForwarder::run_tty_forwarding_fd(tty_read_fd, out_write_fd, close_rx, &echo_clone)
        });

        // Send normal text, arrow key CSI, SS3, BS, UTF-8, CR, and ^D
        let payload = b"ab\x1b[A\x1bOP\x08\xc3\xa9\r\x04";
        unsafe { write_to_pipe(tty_write_fd, payload).unwrap() };

        // Read the exact expected bytes before signalling stop
        let expected = b"ab\x7f\xc3\xa9\n\x04";
        let mut received = vec![0u8; expected.len()];
        let mut reader = unsafe { File::from_raw_fd(out_read_fd) };
        reader.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);

        close_tx.send(()).unwrap();
        handle.join().unwrap().unwrap();

        unsafe {
            libc::close(tty_write_fd);
            libc::close(tty_read_fd);
            libc::close(out_write_fd);
        }

        // Verify stop() did not send an extra ^C
        let mut extra = Vec::new();
        reader.read_to_end(&mut extra).unwrap();
        assert!(extra.is_empty(), "unexpected trailing bytes: {:?}", extra);
    }
}
