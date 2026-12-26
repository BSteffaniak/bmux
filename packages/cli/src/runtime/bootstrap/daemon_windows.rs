//! Start the background server without handing it the caller's handles.
//!
//! A Windows child inherits every inheritable handle of its parent, not only
//! the standard handles it is given, and `std::process::Command` always enables
//! inheritance. A daemon started from an SSH session, or from a script that
//! captures output, would hold the caller's pipes open for its whole life: the
//! reader never sees end of file and waits on the server. The caller cannot
//! clear those handles itself (its shell keeps more inheritable copies than its
//! standard handles), so the daemon is created with
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, which limits inheritance to the
//! standard handles it is given.
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JobObjectBasicLimitInformation, QueryInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

/// A started daemon, as much of `std::process::Child` as startup needs.
pub(super) struct DaemonChild {
    process: OwnedHandle,
    pid: u32,
}

impl DaemonChild {
    pub(super) const fn id(&self) -> u32 {
        self.pid
    }

    pub(super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.wait_for(0)
    }

    #[cfg(test)]
    pub(super) fn wait(&self) -> io::Result<ExitStatus> {
        self.wait_for(windows_sys::Win32::System::Threading::INFINITE)?
            .ok_or_else(|| io::Error::other("process did not exit"))
    }

    fn wait_for(&self, milliseconds: u32) -> io::Result<Option<ExitStatus>> {
        let process = self.process.as_raw_handle();
        // SAFETY: the process handle is owned and valid.
        match unsafe { WaitForSingleObject(process, milliseconds) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: the handle is valid and `code` is a valid output.
                if unsafe { GetExitCodeProcess(process, &raw mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Start `command` detached: without a console, outside the caller's job, with
/// null stdin and stdout, `stderr` as its standard error, and no other handle.
pub(super) fn spawn(command: &Command, stderr: &File) -> io::Result<DaemonChild> {
    spawn_with(command, stderr, CREATE_BREAKAWAY_FROM_JOB).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied && caller_job_forbids_breakaway() {
            io::Error::new(
                error.kind(),
                "the program that started bmux does not let background programs outlive it \
                 (its job object forbids breakaway); start the server from an ordinary \
                 terminal, or run it in the foreground with `bmux server start`",
            )
        } else {
            error
        }
    })
}

/// Whether this process is in a job whose processes cannot start one outside it.
/// Only the immediate job decides that, not the jobs it is nested in.
fn caller_job_forbids_breakaway() -> bool {
    let mut in_job = 0;
    // SAFETY: the pseudo handle is valid, a null job means any job, and `in_job` is
    // a valid output.
    if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &raw mut in_job) } == 0
        || in_job == 0
    {
        return false;
    }
    let Ok(size) = u32::try_from(size_of::<JOBOBJECT_BASIC_LIMIT_INFORMATION>()) else {
        return false;
    };
    // SAFETY: an all-zero value is a valid output buffer.
    let mut limits: JOBOBJECT_BASIC_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a null job means this process's immediate job, and `limits` holds
    // `size` writable bytes of the type this class returns.
    let queried = unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectBasicLimitInformation,
            (&raw mut limits).cast(),
            size,
            null_mut(),
        )
    };
    queried != 0 && limits.LimitFlags & JOB_OBJECT_LIMIT_BREAKAWAY_OK == 0
}

/// As [`spawn`], but inside the caller's job. Test runners (cargo, nextest)
/// hold their tests in a job that forbids breakaway.
#[cfg(test)]
pub(super) fn spawn_in_caller_job(command: &Command, stderr: &File) -> io::Result<DaemonChild> {
    spawn_with(command, stderr, 0)
}

fn spawn_with(command: &Command, stderr: &File, job: u32) -> io::Result<DaemonChild> {
    let nul = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("NUL")?;
    // Inheritable copies exist only until the child is created, and are the
    // only handles it inherits.
    let nul = inheritable_copy(nul.as_raw_handle())?;
    let stderr = inheritable_copy(stderr.as_raw_handle())?;
    let handles: [HANDLE; 2] = [nul.as_raw_handle(), stderr.as_raw_handle()];

    let mut size = 0;
    // SAFETY: a null list only asks for the required size; that call reports
    // ERROR_INSUFFICIENT_BUFFER by design.
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &raw mut size) };
    // `usize` storage aligns the opaque list.
    let mut storage = vec![0_usize; size.div_ceil(size_of::<usize>())];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
    // SAFETY: `storage` holds at least `size` writable bytes.
    if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &raw mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let list = AttributeList(list);
    // SAFETY: `handles` outlives the CreateProcessW call below and the size
    // is exactly that of the array.
    if unsafe {
        UpdateProcThreadAttribute(
            list.0,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: an all-zero STARTUPINFOEXW is a valid empty value.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb =
        u32::try_from(size_of::<STARTUPINFOEXW>()).map_err(io::Error::other)?;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[0];
    startup.StartupInfo.hStdError = handles[1];
    startup.lpAttributeList = list.0;

    let application = terminated(command.get_program())?;
    let mut command_line = command_line(command)?;
    let environment = environment_block(command)?;
    let directory = command
        .get_current_dir()
        .map(|path| terminated(path.as_os_str()))
        .transpose()?;
    // SAFETY: an all-zero PROCESS_INFORMATION is a valid output buffer.
    let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every string is NUL-terminated (the environment block doubly),
    // `command_line` is writable as CreateProcessW requires, and the startup
    // information and its attribute list outlive the call.
    if unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            DETACHED_PROCESS | job | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            directory.as_ref().map_or(null(), Vec::as_ptr),
            &raw const startup.StartupInfo,
            &raw mut information,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateProcessW succeeded, so both handles are open and owned
    // here; the thread handle is not needed.
    unsafe { CloseHandle(information.hThread) };
    Ok(DaemonChild {
        // SAFETY: as above, the process handle is open and owned.
        process: unsafe { OwnedHandle::from_raw_handle(information.hProcess) },
        pid: information.dwProcessId,
    })
}

/// An attribute list initialized by `InitializeProcThreadAttributeList`.
struct AttributeList(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

fn inheritable_copy(handle: HANDLE) -> io::Result<OwnedHandle> {
    let mut copy: HANDLE = null_mut();
    // SAFETY: `handle` is open in this process and `copy` is a valid output.
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            GetCurrentProcess(),
            &raw mut copy,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: DuplicateHandle returned a new handle owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
}

fn terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "embedded NUL in a process argument",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// The program and arguments, quoted as the C runtime parses them back.
fn command_line(command: &Command) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    push_quoted(&mut line, command.get_program(), true)?;
    for argument in command.get_args() {
        line.push(u16::from(b' '));
        push_quoted(&mut line, argument, false)?;
    }
    line.push(0);
    Ok(line)
}

fn push_quoted(line: &mut Vec<u16>, argument: &OsStr, force: bool) -> io::Result<()> {
    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    let units: Vec<u16> = argument.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "embedded NUL in a process argument",
        ));
    }
    let quote = force
        || units.is_empty()
        || units
            .iter()
            .any(|&unit| unit == u16::from(b' ') || unit == u16::from(b'\t'));
    if quote {
        line.push(QUOTE);
    }
    let mut backslashes = 0;
    for unit in units {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // Escape the backslashes before a quote, and the quote itself.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if quote {
        // Backslashes before the closing quote must not escape it.
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
    Ok(())
}

/// This process's environment with the command's changes, as a sorted,
/// doubly NUL-terminated block. Windows names compare case-insensitively.
fn environment_block(command: &Command) -> io::Result<Vec<u16>> {
    let key = |name: &OsStr| name.to_string_lossy().to_uppercase();
    let mut variables: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
        .map(|(name, value)| (key(&name), (name, value)))
        .collect();
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => {
                variables.insert(key(name), (name.to_owned(), value.to_owned()));
            }
            None => {
                variables.remove(&key(name));
            }
        }
    }
    let mut block = Vec::new();
    for (name, value) in variables.into_values() {
        let mut entry = name;
        entry.push("=");
        entry.push(value);
        block.extend(terminated(&entry)?);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(argument: &str) -> String {
        let mut line = Vec::new();
        push_quoted(&mut line, OsStr::new(argument), false).unwrap();
        String::from_utf16(&line).unwrap()
    }

    #[test]
    fn arguments_round_trip_through_c_runtime_quoting() {
        assert_eq!(quoted("plain"), "plain");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("two words"), "\"two words\"");
        assert_eq!(quoted(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quoted(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quoted(r"C:\no\space"), r"C:\no\space");
    }

    #[test]
    fn environment_overrides_replace_case_insensitively_and_remove() {
        let mut command = Command::new("cmd.exe");
        command.env("path", "overridden").env_remove("TEMP");
        let block = String::from_utf16(&environment_block(&command).unwrap()).unwrap();
        let entries: Vec<&str> = block
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .collect();
        assert!(entries.contains(&"path=overridden"));
        assert!(
            !entries
                .iter()
                .any(|entry| entry.to_uppercase().starts_with("PATH=")
                    && *entry != "path=overridden")
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry.to_uppercase().starts_with("TEMP="))
        );
        assert!(block.ends_with("\0\0"));
    }

    #[test]
    fn daemon_inherits_only_its_standard_handles() {
        use std::io::Read as _;
        // A pipe whose write end is inheritable, as an SSH session's is.
        let (mut reader, writer) = std::io::pipe().unwrap();
        let writer = OwnedHandle::from(writer);
        // SAFETY: the handle is open; this only marks it inheritable.
        unsafe {
            windows_sys::Win32::Foundation::SetHandleInformation(
                writer.as_raw_handle(),
                windows_sys::Win32::Foundation::HANDLE_FLAG_INHERIT,
                windows_sys::Win32::Foundation::HANDLE_FLAG_INHERIT,
            );
        }
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let log = File::create(root.path().join("stderr.log")).unwrap();
        let mut command = Command::new(std::env::var_os("COMSPEC").unwrap());
        command.args(["/C", "ping -n 3 127.0.0.1 >NUL"]);
        let child = spawn_in_caller_job(&command, &log).unwrap();
        drop(writer);
        // The child still runs, but holds no copy of the write end.
        let mut contents = Vec::new();
        reader.read_to_end(&mut contents).unwrap();
        assert!(
            child.try_wait().unwrap().is_none(),
            "end of file before the child exited"
        );
        assert!(child.wait().unwrap().success());
    }
}
