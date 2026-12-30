//! Jobs of Windows: programs that are ended together. Elsewhere a group of processes is that.

pub use system::Job;

#[cfg(windows)]
mod system {
    use std::io;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };

    /// A job with a name. A program that knows the name joins it, and all that it starts from then
    /// on is in it, too. All of that ends with this value, also when this process is killed.
    pub struct Job(OwnedHandle);

    impl Job {
        pub fn new(name: &str) -> io::Result<Self> {
            let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: The name ends with a zero and lives until the call is over. Attributes need
            // not be given.
            let handle = unsafe { CreateJobObjectW(null(), name.as_ptr()) };
            // SAFETY: It takes nothing.
            let error = unsafe { GetLastError() };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: It is new, and nobody else has it.
            let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
            // That of somebody else, whose programs would end with ours.
            if error == ERROR_ALREADY_EXISTS {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = u32::try_from(size_of_val(&limits)).map_err(io::Error::other)?;
            // SAFETY: The handle is open, and `limits` is what this kind needs, with its size.
            let is_set = unsafe {
                SetInformationJobObject(
                    job.0.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size,
                )
            };
            if is_set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// How many programs of it run.
        pub fn count(&self) -> u32 {
            let mut found = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            let size = u32::try_from(size_of_val(&found)).unwrap_or(0);
            // SAFETY: The handle is open, and `found` has room for what this kind tells.
            let is_known = unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&raw mut found).cast(),
                    size,
                    null_mut(),
                )
            };
            if is_known == 0 {
                return 0;
            }
            found.ActiveProcesses
        }

        /// Ends them at once. They are gone some time later.
        pub fn end(&self) {
            // SAFETY: The handle is open.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
    }
}

#[cfg(not(windows))]
mod system {
    use std::convert::Infallible;
    use std::io;

    /// There is none.
    pub struct Job(Infallible);

    impl Job {
        pub fn new(_: &str) -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub const fn count(&self) -> u32 {
            match self.0 {}
        }

        pub const fn end(&self) {
            match self.0 {}
        }
    }
}
