//! Start Piper inside its Windows job as part of CreateProcessW.
use super::job::Job;
use std::{
    ffi::{c_void, OsStr},
    fs::{File, OpenOptions},
    io::{self, Read},
    mem::{size_of, MaybeUninit},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::ExitStatusExt,
    },
    path::Path,
    process::ExitStatus,
    ptr::{null, null_mut},
};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x00080000;
const STARTF_USESTDHANDLES: u32 = 0x100;
const HANDLE_LIST: usize = 0x00020002;
const JOB_LIST: usize = 0x0002000d;
const INHERIT: u32 = 1;
const WAIT_TIMEOUT: u32 = 258;
const BROKEN_PIPE: i32 = 109;
const PIPE_NOT_CONNECTED: i32 = 233;
const PIPE_BUFFER_BYTES: u32 = 4096;

#[repr(C)]
struct StartupInfo {
    size: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    position_and_size: [u32; 7],
    flags: u32,
    show_window: u16,
    reserved_size: u16,
    reserved_bytes: *mut u8,
    stdin: RawHandle,
    stdout: RawHandle,
    stderr: RawHandle,
}

#[repr(C)]
struct StartupInfoEx {
    startup: StartupInfo,
    attributes: *mut c_void,
}

#[repr(C)]
struct ProcessInfo {
    process: RawHandle,
    thread: RawHandle,
    pid: u32,
    tid: u32,
}

struct Attributes(Vec<MaybeUninit<usize>>);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: the null sizing call only writes the required allocation length.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut words = vec![MaybeUninit::uninit(); bytes.div_ceil(size_of::<usize>())];
        // SAFETY: the provided buffer is aligned and at least bytes long.
        if unsafe { InitializeProcThreadAttributeList(words.as_mut_ptr().cast(), 2, 0, &mut bytes) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(words))
    }

    fn raw(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }

    /// The caller keeps the value live until this list is destroyed.
    unsafe fn handles(&mut self, attribute: usize, handles: &[RawHandle]) -> io::Result<()> {
        // SAFETY: the list is initialized and the caller guarantees the value's lifetime.
        check(unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                attribute,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                null_mut(),
                null_mut(),
            )
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: destroy the initialized list before freeing its backing buffer.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn make_inheritable(handle: &impl AsRawHandle) -> io::Result<()> {
    // SAFETY: handle is owned by the caller.
    check(unsafe { SetHandleInformation(handle.as_raw_handle(), INHERIT, INHERIT) })
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    // SAFETY: valid outputs. Null attributes create non-inheritable handles.
    check(unsafe { CreatePipe(&mut read, &mut write, null(), PIPE_BUFFER_BYTES) })?;
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    })
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in Piper path",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn command_line(executable: &Path, args: &[&OsStr]) -> io::Result<Vec<u16>> {
    // Piper's arguments are fixed switches and real Windows paths. Quotes cannot
    // occur in either, so only trailing backslashes need escaping in quoted arguments.
    let mut command = Vec::new();
    for arg in std::iter::once(executable.as_os_str()).chain(args.iter().copied()) {
        if !command.is_empty() {
            command.push(u16::from(b' '));
        }
        let encoded = wide(arg)?;
        let encoded = &encoded[..encoded.len() - 1];
        if encoded.contains(&u16::from(b'"')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "quote in Piper argument",
            ));
        }
        command.push(u16::from(b'"'));
        command.extend_from_slice(encoded);
        command.extend(
            encoded
                .iter()
                .rev()
                .copied()
                .take_while(|&unit| unit == u16::from(b'\\')),
        );
        command.push(u16::from(b'"'));
    }
    command.push(0);
    Ok(command)
}

pub(super) struct Process {
    handle: OwnedHandle,
    job: Option<Job>,
}

impl Process {
    pub(super) fn start(
        exe: &Path,
        cwd: &Path,
        args: &[&OsStr],
    ) -> io::Result<(Self, File, Output)> {
        let (process, stdin, stdout, _) = Self::create(exe, cwd, args, 0)?;
        let output = Output {
            pipe: stdout,
            process: process.handle.try_clone()?,
        };
        Ok((process, stdin, output))
    }

    fn create(
        exe: &Path,
        cwd: &Path,
        args: &[&OsStr],
        flags: u32,
    ) -> io::Result<(Self, File, File, u32)> {
        let executable = wide(exe.as_os_str())?;
        let directory = wide(cwd.as_os_str())?;
        let mut command = command_line(exe, args)?;
        let job = Job::new()?;
        let (child_stdin, parent_stdin) = pipe()?;
        make_inheritable(&child_stdin)?;
        let (parent_stdout, child_stdout) = pipe()?;
        make_inheritable(&child_stdout)?;
        let stderr = OpenOptions::new().write(true).open(r"\\.\NUL")?;
        make_inheritable(&stderr)?;
        let stdio = [
            child_stdin.as_raw_handle(),
            child_stdout.as_raw_handle(),
            stderr.as_raw_handle(),
        ];
        let jobs = [job.handle()];
        let mut attributes = Attributes::new()?;
        // SAFETY: both arrays and their handles outlive the attribute list.
        unsafe {
            attributes.handles(HANDLE_LIST, &stdio)?;
            attributes.handles(JOB_LIST, &jobs)?;
        }
        let startup = StartupInfoEx {
            startup: StartupInfo {
                size: size_of::<StartupInfoEx>() as u32,
                flags: STARTF_USESTDHANDLES,
                stdin: stdio[0],
                stdout: stdio[1],
                stderr: stdio[2],
                reserved: null_mut(),
                desktop: null_mut(),
                title: null_mut(),
                position_and_size: [0; 7],
                show_window: 0,
                reserved_size: 0,
                reserved_bytes: null_mut(),
            },
            attributes: attributes.raw(),
        };
        let mut info = MaybeUninit::<ProcessInfo>::uninit();
        // SAFETY: all inputs stay live and properly terminated. Windows assigns
        // the job during process creation and inherits only the listed stdio handles.
        check(unsafe {
            CreateProcessW(
                executable.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT | flags,
                null(),
                directory.as_ptr(),
                &startup,
                info.as_mut_ptr(),
            )
        })?;
        // SAFETY: a successful CreateProcessW transfers both handles to this call.
        let info = unsafe { info.assume_init() };
        let handle = unsafe { OwnedHandle::from_raw_handle(info.process) };
        drop(unsafe { OwnedHandle::from_raw_handle(info.thread) });
        drop(attributes);
        Ok((
            Self {
                handle,
                job: Some(job),
            },
            parent_stdin.into(),
            parent_stdout.into(),
            info.pid,
        ))
    }

    pub(super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        // SAFETY: the process handle remains valid while borrowed.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } {
            0 => {
                let mut code = 0;
                check(unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) })?;
                Ok(Some(ExitStatus::from_raw(code)))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn stop(&mut self) {
        let Some(job) = self.job.take() else { return };
        drop(job);
        // SAFETY: the handle is live. The private job has already been closed.
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), u32::MAX) };
    }
}

/// Read available PCM without depending on EOF from other inherited handles.
pub(super) struct Output {
    pipe: File,
    process: OwnedHandle,
}

impl Output {
    fn available(&self) -> io::Result<Option<usize>> {
        let mut bytes = 0;
        // SAFETY: the pipe is live and bytes is a valid output.
        let result = unsafe {
            PeekNamedPipe(
                self.pipe.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut bytes,
                null_mut(),
            )
        };
        match check(result) {
            Ok(()) => Ok(Some(bytes as usize)),
            Err(error)
                if matches!(error.raw_os_error(), Some(BROKEN_PIPE | PIPE_NOT_CONNECTED)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

impl Read for Output {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let Some(mut available) = self.available()? else {
                return Ok(0);
            };
            if available == 0 {
                // A concurrent legacy process launch could inherit the writer.
                // Piper's own exit still ends this stream, even without pipe EOF.
                match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 2) } {
                    WAIT_TIMEOUT => continue,
                    0 => {
                        // Drain anything written between the first peek and exit.
                        available = self.available()?.unwrap_or(0);
                        if available == 0 {
                            return Ok(0);
                        }
                    }
                    _ => return Err(io::Error::last_os_error()),
                }
            }
            // This is the only reader. Reading up to the queued byte count cannot
            // wait for another write, including when Piper has been terminated.
            let count = available.min(buffer.len());
            return self.pipe.read(&mut buffer[..count]);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn CreatePipe(
        read: *mut RawHandle,
        write: *mut RawHandle,
        security: *const c_void,
        size: u32,
    ) -> i32;
    fn PeekNamedPipe(
        pipe: RawHandle,
        buffer: *mut c_void,
        buffer_size: u32,
        read: *mut u32,
        available: *mut u32,
        remaining: *mut u32,
    ) -> i32;
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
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
        value: *const c_void,
        size: usize,
        previous: *mut c_void,
        returned: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
    fn CreateProcessW(
        application: *const u16,
        command: *mut u16,
        process_security: *const c_void,
        thread_security: *const c_void,
        inherit: i32,
        flags: u32,
        environment: *const c_void,
        cwd: *const u16,
        startup: *const StartupInfoEx,
        info: *mut ProcessInfo,
    ) -> i32;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    fn GetExitCodeProcess(handle: RawHandle, code: *mut u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };

    const CREATE_SUSPENDED: u32 = 4;
    const SYNCHRONIZE: u32 = 0x00100000;
    const PROCESS_TERMINATE: u32 = 1;
    const OWNER_ENV: &str = "LEX_QA_ATOMIC_PIPER_OWNER";

    #[test]
    #[ignore = "creates a suspended process and terminates its test owner on Windows"]
    fn piper_dies_before_first_instruction_when_owner_crashes() {
        let executable = std::env::current_exe().unwrap();
        if std::env::var_os(OWNER_ENV).is_some() {
            // Suspend at process creation: the child cannot read stdin, exit on EOF,
            // or execute a user-mode instruction before its owner is terminated.
            let piper = std::env::var_os("LEX_MODEL_TEST_ASSETS")
                .map(std::path::PathBuf::from)
                .map_or(executable, |assets| assets.join("runtime/piper/piper.exe"));
            assert!(
                piper.is_file(),
                "missing Piper test executable: {}",
                piper.display()
            );
            let (_process, _stdin, _stdout, pid) =
                Process::create(&piper, piper.parent().unwrap(), &[], CREATE_SUSPENDED).unwrap();
            println!("PIPER_PID={pid}");
            io::stdout().flush().unwrap();
            std::thread::park();
            return;
        }

        let mut owner = Command::new(executable)
            .args([
                "--ignored",
                "--exact",
                "tts::process::tests::piper_dies_before_first_instruction_when_owner_crashes",
                "--nocapture",
            ])
            .env(OWNER_ENV, "1")
            .stdout(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let output = owner.stdout.take().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let pid = BufReader::new(output)
                .lines()
                .map_while(Result::ok)
                .find_map(|line| {
                    line.split_once("PIPER_PID=")
                        .and_then(|(_, pid)| pid.trim().parse::<u32>().ok())
                });
            let _ = send.send(pid);
        });
        let pid = receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .ok()
            .flatten();
        let handle = pid.and_then(|pid| {
            // SAFETY: OpenProcess returns a new owned handle on success.
            let raw = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
            (!raw.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(raw) })
        });
        let before = handle
            .as_ref()
            .map(|h| unsafe { WaitForSingleObject(h.as_raw_handle(), 0) });
        let killed = owner.kill();
        owner.wait().unwrap();
        killed.unwrap();
        let handle = handle.expect("owner must create a child");
        assert_eq!(before, Some(WAIT_TIMEOUT));
        let started = std::time::Instant::now();
        let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), 2000) };
        if status != 0 {
            // SAFETY: this is the suspended child created by our test owner.
            unsafe {
                TerminateProcess(handle.as_raw_handle(), 1);
                WaitForSingleObject(handle.as_raw_handle(), 2000);
            }
        }
        assert_eq!(status, 0, "Piper outlived its test owner");

        eprintln!(
            "Suspended child {pid:?} stopped within {:?} after owner's exit",
            started.elapsed()
        );
    }

    #[test]
    fn stdout_drains_when_another_writer_handle_is_still_open() {
        let executable = std::env::current_exe().unwrap();
        let (mut child, _, _, _) = Process::create(
            &executable,
            executable.parent().unwrap(),
            &[],
            CREATE_SUSPENDED,
        )
        .unwrap();
        let (read, write) = pipe().unwrap();
        let mut writer = File::from(write);
        writer.write_all(b"pcm").unwrap();
        let output = Output {
            pipe: read.into(),
            process: child.handle.try_clone().unwrap(),
        };
        child.stop();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut pcm = Vec::new();
            output.take(4).read_to_end(&mut pcm).unwrap();
            let _ = send.send(pcm);
        });
        let result = receive.recv_timeout(std::time::Duration::from_secs(2));
        drop(writer);
        reader.join().unwrap();
        assert_eq!(result.unwrap(), b"pcm");
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
        fn TerminateProcess(handle: RawHandle, exit_code: u32) -> i32;
    }
}
