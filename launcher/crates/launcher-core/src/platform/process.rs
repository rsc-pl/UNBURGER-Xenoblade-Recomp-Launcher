// SPDX-License-Identifier: GPL-3.0-or-later
//! Process creation and process-tree ownership seam.
//!
//! Linux keeps process groups and negative-PID signals. Windows creates a Job Object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, creates the child suspended with `CreateProcessW` and
//! assigns it to the job before resuming the initial thread. Detached successors (restart and the
//! update helper) are the only spawns outside a job. No shell command line is ever constructed.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::text::{quote_windows_arg, windows_command_line};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KillPolicy {
    /// Dropping the child kills and reaps its process tree.
    #[default]
    KillTreeOnDrop,
    /// A detached successor is never killed by the launcher; its result is observed on disk.
    DetachedSuccessor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StdioMode {
    #[default]
    Null,
    Piped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<OsString, OsString>,
    pub env_remove: Vec<OsString>,
    pub stdin: StdioMode,
    pub stdout: StdioMode,
    pub stderr: StdioMode,
    pub create_no_window: bool,
    pub kill_policy: KillPolicy,
}

impl ProcessSpec {
    pub fn new(program: impl Into<OsString>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            stdin: StdioMode::Null,
            stdout: StdioMode::Null,
            stderr: StdioMode::Null,
            create_no_window: true,
            kill_policy: KillPolicy::KillTreeOnDrop,
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: Option<i32>,
    pub success: bool,
}

impl ExitStatus {
    pub fn from_code(code: Option<i32>) -> Self {
        Self {
            code,
            success: code == Some(0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessError {
    Spawn(String),
    Io(String),
    JobAssignmentFailed(String),
    TimedOut,
    Unsupported(String),
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProcessError::Spawn(message) => f.write_str(message),
            ProcessError::Io(message) => f.write_str(message),
            ProcessError::JobAssignmentFailed(message) => {
                write!(f, "job assignment failed: {message}")
            }
            ProcessError::TimedOut => f.write_str("process wait timed out"),
            ProcessError::Unsupported(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ProcessError {}

pub trait ProcessHost: Send + Sync {
    fn spawn(&self, spec: &ProcessSpec) -> Result<ManagedChild, ProcessError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProcessHost;

impl SystemProcessHost {
    pub fn new() -> Self {
        Self
    }
}

impl ProcessHost for SystemProcessHost {
    fn spawn(&self, spec: &ProcessSpec) -> Result<ManagedChild, ProcessError> {
        imp::spawn(spec)
    }
}

/// Owned child process and its process-tree ownership handle.
pub struct ManagedChild {
    inner: imp::ChildInner,
}

impl ManagedChild {
    pub fn id(&self) -> u32 {
        self.inner.id()
    }

    pub fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>> {
        self.inner.take_stdout()
    }

    pub fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
        self.inner.take_stderr()
    }

    pub fn take_stdin(&mut self) -> Option<Box<dyn Write + Send>> {
        self.inner.take_stdin()
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
        self.inner.try_wait()
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<ExitStatus>, ProcessError> {
        self.inner.wait_timeout(timeout)
    }

    pub fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError> {
        self.inner.terminate_tree(grace)
    }
}

/// Start a console-subsystem child without opening a console window on Windows.
///
/// The helper sets `CREATE_NO_WINDOW` (`0x0800_0000`) on Windows. Standard handles, pipes, output
/// capture and exit status are unchanged. On other hosts it is a no-op.
pub fn quiet_command(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Build the Windows command line string for a spec. Only the textual quoting contract lives
/// here; the Windows spawn implementation converts it to wide form.
pub fn render_windows_command_line(program: &str, args: &[String]) -> String {
    windows_command_line(program, args)
}

/// Quote helper re-exported for callers that only need one token.
pub fn quote_argument(arg: &str) -> String {
    quote_windows_arg(arg)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    pub struct ChildInner {
        child: Child,
        kill_policy: KillPolicy,
        reaped: bool,
    }

    pub fn spawn(spec: &ProcessSpec) -> Result<ManagedChild, ProcessError> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        command.current_dir(&spec.cwd);
        for key in &spec.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        let (stdin, stdout, stderr) = if spec.kill_policy == KillPolicy::DetachedSuccessor {
            (Stdio::null(), Stdio::null(), Stdio::null())
        } else {
            (
                stdio_mode(spec.stdin),
                stdio_mode(spec.stdout),
                stdio_mode(spec.stderr),
            )
        };
        command.stdin(stdin).stdout(stdout).stderr(stderr);
        // Every spawned process gets its own process group so a detached successor also leaves
        // the launcher's terminal group; the drop guard still decides whether it is notified.
        command.process_group(0);
        let child = command.spawn().map_err(|error| {
            ProcessError::Spawn(format!(
                "could not start {}: {error}",
                spec.program.to_string_lossy()
            ))
        })?;
        Ok(ManagedChild {
            inner: ChildInner {
                child,
                kill_policy: spec.kill_policy,
                reaped: false,
            },
        })
    }

    fn stdio_mode(mode: StdioMode) -> Stdio {
        match mode {
            StdioMode::Null => Stdio::null(),
            StdioMode::Piped => Stdio::piped(),
        }
    }

    fn signal_tree(pid: u32, signal: i32, group: bool) {
        if pid == 0 || pid > i32::MAX as u32 {
            return;
        }
        let target = if group { -(pid as i32) } else { pid as i32 };
        unsafe {
            libc::kill(target, signal);
        }
    }

    impl ChildInner {
        pub fn id(&self) -> u32 {
            self.child.id()
        }

        pub fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>> {
            self.child
                .stdout
                .take()
                .map(|reader| Box::new(reader) as Box<dyn Read + Send>)
        }

        pub fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
            self.child
                .stderr
                .take()
                .map(|reader| Box::new(reader) as Box<dyn Read + Send>)
        }

        pub fn take_stdin(&mut self) -> Option<Box<dyn Write + Send>> {
            self.child
                .stdin
                .take()
                .map(|writer| Box::new(writer) as Box<dyn Write + Send>)
        }

        pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    Ok(Some(ExitStatus::from_code(status.code())))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(ProcessError::Io(format!(
                    "could not wait for child: {error}"
                ))),
            }
        }

        pub fn wait_timeout(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ExitStatus>, ProcessError> {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if let Some(status) = self.try_wait()? {
                    return Ok(Some(status));
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        pub fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError> {
            if self.reaped {
                return Ok(());
            }
            let pid = self.child.id();
            let group = self.kill_policy == KillPolicy::KillTreeOnDrop;
            signal_tree(pid, libc::SIGTERM, group);
            let deadline = std::time::Instant::now() + grace;
            loop {
                if self.try_wait()?.is_some() {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            signal_tree(pid, libc::SIGKILL, group);
            if !group {
                signal_tree(pid, libc::SIGKILL, true);
            }
            // The direct child must be reaped so no zombie remains.
            let status = self
                .child
                .wait()
                .map_err(|error| ProcessError::Io(format!("could not reap child: {error}")))?;
            self.reaped = true;
            let _ = status;
            Ok(())
        }
    }

    impl Drop for ChildInner {
        fn drop(&mut self) {
            if self.kill_policy == KillPolicy::KillTreeOnDrop && !self.reaped {
                let pid = self.child.id();
                signal_tree(pid, libc::SIGKILL, true);
                let _ = self.child.wait();
                self.reaped = true;
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::{c_void, OsStr};
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::platform::text::os_str_to_utf8_strict;

    type Handle = isize;
    const INVALID_HANDLE_VALUE: Handle = -1;
    const NULL_HANDLE: Handle = 0;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x102;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const HANDLE_FLAG_INHERIT: u32 = 0x1;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        reserved2_size: u16,
        reserved2: *mut u8,
        std_input: Handle,
        std_output: Handle,
        std_error: Handle,
    }

    #[repr(C)]
    struct StartupInfoExW {
        startup: StartupInfoW,
        attribute_list: *mut c_void,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        process_id: u32,
        thread_id: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: u32, info: *mut c_void, length: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn CreateProcessW(
            application: *const u16,
            command_line: *mut u16,
            process_attributes: *mut c_void,
            thread_attributes: *mut c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *mut c_void,
            process_info: *mut ProcessInformation,
        ) -> i32;
        fn ResumeThread(thread: Handle) -> u32;
        fn TerminateProcess(process: Handle, code: u32) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreatePipe(
            read: *mut Handle,
            write: *mut Handle,
            attributes: *mut SecurityAttributes,
            size: u32,
        ) -> i32;
        fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
        fn CreateFileW(
            path: *const u16,
            access: u32,
            share: u32,
            security: *mut u8,
            creation: u32,
            flags: u32,
            template: *mut u8,
        ) -> isize;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *mut c_void,
            size: usize,
            previous: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
    }

    static PIPE_COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct ChildInner {
        pid: u32,
        job: Handle,
        process: Handle,
        kill_policy: KillPolicy,
        reaped: bool,
        exit_code: Option<i32>,
        stdout: Option<Handle>,
        stderr: Option<Handle>,
        stdin: Option<Handle>,
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_os(value: &OsStr) -> Result<Vec<u16>, ProcessError> {
        os_str_to_utf8_strict(value)
            .map_err(|error| {
                ProcessError::Spawn(format!("unrepresentable process argument: {error}"))
            })
            .map(|text| text.encode_utf16().chain(std::iter::once(0)).collect())
    }

    fn os_to_string(value: &OsStr) -> Result<String, ProcessError> {
        os_str_to_utf8_strict(value)
            .map_err(|error| ProcessError::Spawn(format!("unrepresentable process value: {error}")))
    }

    fn create_job() -> Result<Handle, ProcessError> {
        let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if job == NULL_HANDLE {
            return Err(ProcessError::Spawn(format!(
                "could not create Job Object: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut info = ExtendedLimitInformation::default();
        info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<ExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            unsafe {
                CloseHandle(job);
            }
            return Err(ProcessError::Spawn(format!(
                "could not configure Job Object: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(job)
    }

    fn inherit_attributes() -> SecurityAttributes {
        SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: ptr::null_mut(),
            inherit: 1,
        }
    }

    fn open_nul(read: bool) -> Result<Handle, ProcessError> {
        let mut attributes = inherit_attributes();
        let name: Vec<u16> = "NUL".encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                if read { GENERIC_READ } else { GENERIC_WRITE },
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &mut attributes as *mut SecurityAttributes as *mut u8,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(ProcessError::Spawn(format!(
                "could not open NUL: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(handle)
    }

    fn create_pipe() -> Result<(Handle, Handle), ProcessError> {
        let mut attributes = inherit_attributes();
        let mut read: Handle = NULL_HANDLE;
        let mut write: Handle = NULL_HANDLE;
        let ok = unsafe { CreatePipe(&mut read, &mut write, &mut attributes, 0) };
        if ok == 0 {
            return Err(ProcessError::Spawn(format!(
                "could not create pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        let _ = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
        Ok((read, write))
    }

    fn close(handle: &mut Handle) {
        if *handle != NULL_HANDLE && *handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(*handle);
            }
            *handle = NULL_HANDLE;
        }
    }

    fn close_option(handle: &mut Option<Handle>) {
        if let Some(value) = handle.as_mut() {
            close(value);
        }
    }

    pub fn spawn(spec: &ProcessSpec) -> Result<ManagedChild, ProcessError> {
        let program = os_to_string(&spec.program)?;
        let mut args = Vec::with_capacity(spec.args.len());
        for arg in &spec.args {
            args.push(os_to_string(arg)?);
        }
        let command_line_text = windows_command_line(&program, &args);
        let mut command_line = wide(&command_line_text);
        let application = wide_os(&spec.program)?;
        let cwd = wide_os(spec.cwd.as_os_str())?;
        let environment = build_environment_block(spec)?;

        if spec.kill_policy == KillPolicy::DetachedSuccessor {
            let mut startup: StartupInfoExW = unsafe { std::mem::zeroed() };
            startup.startup.cb = std::mem::size_of::<StartupInfoExW>() as u32;
            let mut info = ProcessInformation::default();
            let ok = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                    CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_UNICODE_ENVIRONMENT,
                    environment.as_ptr() as *const c_void,
                    cwd.as_ptr(),
                    &mut startup as *mut _ as *mut c_void,
                    &mut info,
                )
            };
            if ok == 0 {
                return Err(ProcessError::Spawn(format!(
                    "could not start detached {}: {}",
                    program,
                    std::io::Error::last_os_error()
                )));
            }
            close(&mut info.thread);
            return Ok(ManagedChild {
                inner: ChildInner {
                    pid: info.process_id,
                    job: NULL_HANDLE,
                    process: info.process,
                    kill_policy: spec.kill_policy,
                    reaped: false,
                    exit_code: None,
                    stdout: None,
                    stderr: None,
                    stdin: None,
                },
            });
        }

        let job = create_job()?;
        let mut child_handles: Vec<Handle> = Vec::new();
        let mut parent_stdin: Option<Handle> = None;
        let mut parent_stdout: Option<Handle> = None;
        let mut parent_stderr: Option<Handle> = None;
        let child_stdin: Handle;
        let child_stdout: Handle;
        let child_stderr: Handle;

        match spec.stdin {
            StdioMode::Null => child_stdin = open_nul(true)?,
            StdioMode::Piped => {
                let (read, write) = create_pipe()?;
                let _ = unsafe { SetHandleInformation(write, HANDLE_FLAG_INHERIT, 0) };
                parent_stdin = Some(write);
                child_stdin = read;
            }
        }
        match spec.stdout {
            StdioMode::Null => child_stdout = open_nul(false)?,
            StdioMode::Piped => {
                let (read, write) = create_pipe()?;
                let _ = unsafe { SetHandleInformation(read, HANDLE_FLAG_INHERIT, 0) };
                parent_stdout = Some(read);
                child_stdout = write;
            }
        }
        match spec.stderr {
            StdioMode::Null => child_stderr = open_nul(false)?,
            StdioMode::Piped => {
                let (read, write) = create_pipe()?;
                let _ = unsafe { SetHandleInformation(read, HANDLE_FLAG_INHERIT, 0) };
                parent_stderr = Some(read);
                child_stderr = write;
            }
        }
        child_handles.extend([child_stdin, child_stdout, child_stderr]);

        let mut attribute_size = 0_usize;
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attribute_size);
        }
        let mut attribute_storage = vec![0_u8; attribute_size.max(8)];
        let list = attribute_storage.as_mut_ptr() as *mut c_void;
        let init_ok = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut attribute_size) };
        if init_ok == 0 {
            cleanup_spawn(
                &mut job.clone(),
                &mut child_handles,
                &mut parent_stdin,
                &mut parent_stdout,
                &mut parent_stderr,
            );
            return Err(ProcessError::Spawn(format!(
                "could not initialise handle list: {}",
                std::io::Error::last_os_error()
            )));
        }
        let update_ok = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                child_handles.as_mut_ptr() as *mut c_void,
                child_handles.len() * std::mem::size_of::<Handle>(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if update_ok == 0 {
            unsafe { DeleteProcThreadAttributeList(list) };
            cleanup_spawn(
                &mut job.clone(),
                &mut child_handles,
                &mut parent_stdin,
                &mut parent_stdout,
                &mut parent_stderr,
            );
            return Err(ProcessError::Spawn(format!(
                "could not set handle list: {}",
                std::io::Error::last_os_error()
            )));
        }

        let mut startup: StartupInfoExW = unsafe { std::mem::zeroed() };
        startup.startup.cb = std::mem::size_of::<StartupInfoExW>() as u32;
        startup.startup.flags = STARTF_USESTDHANDLES;
        startup.startup.std_input = child_stdin;
        startup.startup.std_output = child_stdout;
        startup.startup.std_error = child_stderr;
        startup.attribute_list = list;
        let mut info = ProcessInformation::default();
        let flags = CREATE_UNICODE_ENVIRONMENT
            | CREATE_SUSPENDED
            | EXTENDED_STARTUPINFO_PRESENT
            | if spec.create_no_window {
                CREATE_NO_WINDOW
            } else {
                0
            };
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                1,
                flags,
                environment.as_ptr() as *const c_void,
                cwd.as_ptr(),
                &mut startup as *mut _ as *mut c_void,
                &mut info,
            )
        };
        unsafe { DeleteProcThreadAttributeList(list) };
        for handle in &mut child_handles {
            close(handle);
        }
        if created == 0 {
            let mut job = job;
            close(&mut job);
            let mut parent_stdin = parent_stdin;
            let mut parent_stdout = parent_stdout;
            let mut parent_stderr = parent_stderr;
            close_option(&mut parent_stdin);
            close_option(&mut parent_stdout);
            close_option(&mut parent_stderr);
            return Err(ProcessError::Spawn(format!(
                "could not start {}: {}",
                program,
                std::io::Error::last_os_error()
            )));
        }

        let assigned = unsafe { AssignProcessToJobObject(job, info.process) };
        if assigned == 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                TerminateProcess(info.process, 1);
                WaitForSingleObject(info.process, 5000);
                CloseHandle(info.thread);
                CloseHandle(info.process);
                CloseHandle(job);
            }
            let mut parent_stdin = parent_stdin;
            let mut parent_stdout = parent_stdout;
            let mut parent_stderr = parent_stderr;
            close_option(&mut parent_stdin);
            close_option(&mut parent_stdout);
            close_option(&mut parent_stderr);
            return Err(ProcessError::JobAssignmentFailed(format!(
                "could not assign child to Job Object: {error}"
            )));
        }
        unsafe {
            ResumeThread(info.thread);
            CloseHandle(info.thread);
        }
        Ok(ManagedChild {
            inner: ChildInner {
                pid: info.process_id,
                job,
                process: info.process,
                kill_policy: spec.kill_policy,
                reaped: false,
                exit_code: None,
                stdout: parent_stdout,
                stderr: parent_stderr,
                stdin: parent_stdin,
            },
        })
    }

    fn cleanup_spawn(
        job: &mut Handle,
        handles: &mut Vec<Handle>,
        parent_stdin: &mut Option<Handle>,
        parent_stdout: &mut Option<Handle>,
        parent_stderr: &mut Option<Handle>,
    ) {
        close(job);
        for handle in handles.iter_mut() {
            close(handle);
        }
        handles.clear();
        if let Some(handle) = parent_stdin {
            close(handle);
        }
        if let Some(handle) = parent_stdout {
            close(handle);
        }
        if let Some(handle) = parent_stderr {
            close(handle);
        }
        *parent_stdin = None;
        *parent_stdout = None;
        *parent_stderr = None;
    }

    fn set_env_case_insensitive(
        environment: &mut BTreeMap<String, String>,
        key: String,
        value: String,
    ) {
        if let Some(existing) = environment
            .keys()
            .find(|candidate| candidate.eq_ignore_ascii_case(&key))
            .cloned()
        {
            environment.remove(&existing);
        }
        environment.insert(key, value);
    }

    fn remove_env_case_insensitive(environment: &mut BTreeMap<String, String>, key: &str) {
        if let Some(existing) = environment
            .keys()
            .find(|candidate| candidate.eq_ignore_ascii_case(key))
            .cloned()
        {
            environment.remove(&existing);
        }
    }

    fn build_environment_block(spec: &ProcessSpec) -> Result<Vec<u16>, ProcessError> {
        let mut environment: BTreeMap<String, String> = BTreeMap::new();
        for (key, value) in std::env::vars_os() {
            let key = os_to_string(&key)?;
            let value = os_to_string(&value)?;
            set_env_case_insensitive(&mut environment, key, value);
        }
        for key in &spec.env_remove {
            let key = os_to_string(key)?;
            remove_env_case_insensitive(&mut environment, &key);
        }
        for (key, value) in &spec.env {
            set_env_case_insensitive(&mut environment, os_to_string(key)?, os_to_string(value)?);
        }
        let mut entries: Vec<(String, String)> = environment.into_iter().collect();
        entries.sort_by_key(|(key, _)| key.to_uppercase());
        let mut block: Vec<u16> = Vec::new();
        for (key, value) in entries {
            if key.contains('\0') || value.contains('\0') {
                return Err(ProcessError::Spawn("environment contains NUL".into()));
            }
            block.extend(format!("{key}={value}").encode_utf16());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    impl ChildInner {
        pub fn id(&self) -> u32 {
            self.pid
        }

        pub fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>> {
            self.stdout.take().map(|handle| {
                // SAFETY: the handle is owned exclusively by this child and is transferred once.
                let file = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
                Box::new(file) as Box<dyn Read + Send>
            })
        }

        pub fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
            self.stderr.take().map(|handle| {
                let file = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
                Box::new(file) as Box<dyn Read + Send>
            })
        }

        pub fn take_stdin(&mut self) -> Option<Box<dyn Write + Send>> {
            self.stdin.take().map(|handle| {
                let file = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
                Box::new(file) as Box<dyn Write + Send>
            })
        }

        fn read_exit_code(&self) -> Option<i32> {
            let mut code = 0_u32;
            let ok = unsafe { GetExitCodeProcess(self.process, &mut code) };
            if ok == 0 {
                return None;
            }
            Some(code as i32)
        }

        pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
            if self.reaped {
                return Ok(Some(ExitStatus::from_code(self.exit_code)));
            }
            if self.process == NULL_HANDLE {
                return Ok(None);
            }
            let waited = unsafe { WaitForSingleObject(self.process, 0) };
            if waited == WAIT_OBJECT_0 {
                let code = self.read_exit_code();
                self.exit_code = code;
                self.reaped = true;
                self.close_handles();
                Ok(Some(ExitStatus::from_code(code)))
            } else {
                Ok(None)
            }
        }

        pub fn wait_timeout(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ExitStatus>, ProcessError> {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if let Some(status) = self.try_wait()? {
                    return Ok(Some(status));
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                let remaining = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis()
                    .min(50)
                    .max(1) as u32;
                if self.process != NULL_HANDLE {
                    let waited = unsafe { WaitForSingleObject(self.process, remaining) };
                    if waited == WAIT_OBJECT_0 {
                        continue;
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(remaining as u64));
                }
            }
        }

        pub fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError> {
            if self.process == NULL_HANDLE {
                return Ok(());
            }
            if self.job != NULL_HANDLE {
                unsafe {
                    TerminateJobObject(self.job, 1);
                }
            } else {
                unsafe {
                    TerminateProcess(self.process, 1);
                }
            }
            let grace_ms = grace.as_millis().min(INFINITE as u128 - 1) as u32;
            let mut waited = unsafe { WaitForSingleObject(self.process, grace_ms) };
            if waited == WAIT_TIMEOUT {
                unsafe {
                    TerminateProcess(self.process, 1);
                }
                waited = unsafe { WaitForSingleObject(self.process, INFINITE) };
            }
            let _ = waited;
            self.exit_code = self.read_exit_code();
            self.reaped = true;
            self.close_handles();
            Ok(())
        }

        fn close_handles(&mut self) {
            close(&mut self.process);
            close(&mut self.job);
            if let Some(handle) = self.stdout.as_mut() {
                close(handle);
            }
            if let Some(handle) = self.stderr.as_mut() {
                close(handle);
            }
            if let Some(handle) = self.stdin.as_mut() {
                close(handle);
            }
            self.stdout = None;
            self.stderr = None;
            self.stdin = None;
        }
    }

    impl Drop for ChildInner {
        fn drop(&mut self) {
            if self.kill_policy == KillPolicy::KillTreeOnDrop && !self.reaped {
                if self.job != NULL_HANDLE {
                    unsafe {
                        TerminateJobObject(self.job, 1);
                    }
                }
                if self.process != NULL_HANDLE {
                    unsafe {
                        TerminateProcess(self.process, 1);
                        WaitForSingleObject(self.process, 2000);
                    }
                }
                self.reaped = true;
            }
            self.close_handles();
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    pub struct ChildInner;
    pub fn spawn(_spec: &ProcessSpec) -> Result<ManagedChild, ProcessError> {
        Err(ProcessError::Unsupported(
            "process creation is not implemented on this host".into(),
        ))
    }
    impl ChildInner {
        pub fn id(&self) -> u32 {
            0
        }
        pub fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>> {
            None
        }
        pub fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
            None
        }
        pub fn take_stdin(&mut self) -> Option<Box<dyn Write + Send>> {
            None
        }
        pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
            Err(ProcessError::Unsupported("process".into()))
        }
        pub fn wait_timeout(&mut self, _t: Duration) -> Result<Option<ExitStatus>, ProcessError> {
            Err(ProcessError::Unsupported("process".into()))
        }
        pub fn terminate_tree(&mut self, _g: Duration) -> Result<(), ProcessError> {
            Err(ProcessError::Unsupported("process".into()))
        }
    }
}

#[cfg(test)]
mod spec_tests {
    use super::*;

    #[test]
    fn process_spec_defaults_to_a_hidden_console() {
        let spec = ProcessSpec::new("program", ".");
        assert!(spec.create_no_window);
        assert_eq!(spec.kill_policy, KillPolicy::KillTreeOnDrop);
        assert_eq!(spec.stdin, StdioMode::Null);
        assert_eq!(spec.stdout, StdioMode::Null);
        assert_eq!(spec.stderr, StdioMode::Null);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn quiet_command_keeps_output_capture_on_non_windows() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf out; printf err >&2; exit 7"]);
        let output = quiet_command(&mut command).output().unwrap();
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
        assert_eq!(output.status.code(), Some(7));
    }

    #[test]
    fn spawn_pipes_and_exit_status_are_observed() {
        let host = SystemProcessHost;
        let mut spec = ProcessSpec::new("/bin/sh", ".");
        spec.args = vec!["-c".into(), "printf out; printf err >&2; exit 7".into()];
        spec.stdout = StdioMode::Piped;
        spec.stderr = StdioMode::Piped;
        let mut child = host.spawn(&spec).unwrap();
        let mut stdout = String::new();
        let mut stderr = String::new();
        child
            .take_stdout()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        child
            .take_stderr()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        let status = child.wait_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(stdout, "out");
        assert_eq!(stderr, "err");
        assert_eq!(status.code, Some(7));
        assert!(!status.success);
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn terminate_tree_kills_descendant_and_reaps() {
        let host = SystemProcessHost;
        let mut spec = ProcessSpec::new("/bin/sh", ".");
        spec.args = vec!["-c".into(), "sleep 30 & echo $!; wait".into()];
        spec.stdout = StdioMode::Piped;
        let mut child = host.spawn(&spec).unwrap();
        let descendant = {
            use std::io::{BufRead, BufReader};
            let reader = child.take_stdout().unwrap();
            let mut buffered = BufReader::new(reader);
            let mut line = String::new();
            buffered.read_line(&mut line).unwrap();
            line.trim().parse::<i32>().unwrap()
        };
        assert!(descendant > 1);
        let started = std::time::Instant::now();
        child.terminate_tree(Duration::from_millis(200)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(child.try_wait().unwrap().is_some());
        let mut gone = false;
        for _ in 0..100 {
            if unsafe { libc::kill(descendant, 0) } != 0 {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "descendant {descendant} is still alive");
    }
}
