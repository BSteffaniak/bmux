use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle as _, BorrowedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `SDDL_REVISION_1`, the only security descriptor string revision.
const SDDL_REVISION: u32 = 1;

/// Run `create` with security attributes that make the current user the
/// owner and sole grantee of a protected DACL (no inherited entries).
///
/// `create` receives a pointer to a `SECURITY_ATTRIBUTES`, as Tokio's
/// `ServerOptions::create_with_security_attributes_raw` takes it; the
/// attributes and the descriptor they point to live until `create` returns.
///
/// # Errors
///
/// The current user's identity or the descriptor cannot be built, or `create`
/// fails.
pub fn with_private_attributes<T>(
    create: impl FnOnce(*mut c_void) -> io::Result<T>,
) -> io::Result<T> {
    let sid = CurrentUser::query()?.sid_string()?;
    // Owner and sole grantee are the current user; `P` admits no inherited entries.
    let sddl: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: `sddl` is NUL-terminated and `descriptor` is a valid output; the
    // descriptor is LocalAlloc'd and freed by `LocalAllocation`.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION,
            &raw mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let descriptor = LocalAllocation(descriptor);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    create(std::ptr::from_mut(&mut attributes).cast::<c_void>())
}

/// Refuse a pipe the current user does not own.
///
/// # Errors
///
/// The pipe's owner cannot be read (the handle needs `READ_CONTROL`, which
/// opening for reading includes), or it is not the current user
/// (`PermissionDenied`).
pub fn verify_owned_by_current_user(pipe: BorrowedHandle<'_>) -> io::Result<()> {
    let user = CurrentUser::query()?;
    let mut owner: PSID = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the borrowed handle is open; every output pointer is valid.
    let error = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error.cast_signed()));
    }
    // `owner` points into the descriptor, which this keeps alive.
    let _descriptor = LocalAllocation(descriptor);
    // SAFETY: both SIDs are valid while `user` and `_descriptor` live.
    if owner.is_null() || unsafe { EqualSid(owner, user.sid()) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "named pipe is owned by another user",
        ));
    }
    Ok(())
}

/// The process id of the client connected to the server instance `pipe`.
///
/// # Errors
///
/// No client is connected, or the handle is not a pipe server's.
pub fn client_process_id(pipe: BorrowedHandle<'_>) -> io::Result<u32> {
    let mut peer = 0;
    // SAFETY: the borrowed handle is open and `peer` is a valid output.
    if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &raw mut peer) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(peer)
}

/// The current process's user, as its token reports it.
struct CurrentUser(Vec<usize>);

impl CurrentUser {
    fn query() -> io::Result<Self> {
        let mut raw: HANDLE = null_mut();
        // SAFETY: the current-process pseudo-handle is always valid and `raw`
        // is a valid output.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(raw);
        let mut size = 0;
        // SAFETY: a null buffer only asks for the required size.
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &raw mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        // `usize` storage aligns the TOKEN_USER and the SID that follows it.
        let mut buffer = vec![0_usize; (size as usize).div_ceil(size_of::<usize>())];
        // SAFETY: the buffer holds at least `size` writable bytes.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &raw mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(buffer))
    }

    const fn sid(&self) -> PSID {
        // SAFETY: a successful query wrote a TOKEN_USER at the buffer's start.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn sid_string(&self) -> io::Result<String> {
        let mut text = null_mut();
        // SAFETY: the SID is valid; `text` receives a LocalAlloc'd string.
        if unsafe { ConvertSidToStringSidW(self.sid(), &raw mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _allocation = LocalAllocation(text.cast());
        let mut len = 0;
        // SAFETY: the string is NUL-terminated.
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` initialized UTF-16 units precede the terminator.
        String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) })
            .map_err(io::Error::other)
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: this wrapper exclusively owns the valid handle.
        unsafe { CloseHandle(self.0) };
    }
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a LocalAlloc-ing API and is freed once.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::{AsHandle as _, FromRawHandle as _};
    use windows_sys::Win32::Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    };

    /// The first instance of `name`, created with the private attributes.
    fn private_server(name: &str) -> std::os::windows::io::OwnedHandle {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        with_private_attributes(|attributes| {
            // SAFETY: the name is NUL-terminated and the attributes outlive the call.
            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    0,
                    0,
                    0,
                    attributes.cast(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                Err(io::Error::last_os_error())
            } else {
                // SAFETY: a valid handle this call exclusively owns.
                Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) })
            }
        })
        .unwrap()
    }

    fn pipe_name() -> String {
        format!(
            r"\\.\pipe\bmux-named-pipe-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )
    }

    #[test]
    fn server_pipe_is_owned_by_and_private_to_the_current_user() {
        let name = pipe_name();
        let server = private_server(&name);
        let user = CurrentUser::query().unwrap();

        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: the server handle is valid and every output pointer is valid.
        let error = unsafe {
            GetSecurityInfo(
                server.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &raw mut owner,
                null_mut(),
                &raw mut dacl,
                null_mut(),
                &raw mut descriptor,
            )
        };
        assert_eq!(error, 0);
        let _descriptor = LocalAllocation(descriptor);
        // SAFETY: the SIDs and ACL live in the descriptor kept above.
        unsafe {
            assert_ne!(EqualSid(owner, user.sid()), 0, "owner is the current user");
            let mut information: ACL_SIZE_INFORMATION = std::mem::zeroed();
            assert_ne!(
                GetAclInformation(
                    dacl,
                    std::ptr::from_mut(&mut information).cast(),
                    u32::try_from(size_of::<ACL_SIZE_INFORMATION>()).unwrap(),
                    AclSizeInformation,
                ),
                0
            );
            assert_eq!(information.AceCount, 1, "no inherited or broad entries");
            let mut ace = null_mut();
            assert_ne!(GetAce(dacl, 0, &raw mut ace), 0);
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            assert_eq!((*ace).Header.AceType, 0, "an allow entry");
            let grantee = std::ptr::addr_of!((*ace).SidStart).cast_mut().cast();
            assert_ne!(EqualSid(grantee, user.sid()), 0, "granted only to the user");
        }

        // The owner check admits the pipe this user created, and the server
        // sees this process as its client.
        let client = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
            .unwrap();
        verify_owned_by_current_user(client.as_handle()).unwrap();
        // SAFETY: the server handle is valid; it is not overlapped, and the
        // client is already connected.
        if unsafe { ConnectNamedPipe(server.as_raw_handle(), null_mut()) } == 0 {
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(ERROR_PIPE_CONNECTED.cast_signed())
            );
        }
        assert_eq!(
            client_process_id(server.as_handle()).unwrap(),
            std::process::id()
        );
    }
}
