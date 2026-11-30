//! Named pipes private to the current user.
//!
//! Every server instance is created with a protected DACL that grants only the
//! current user, so other accounts can neither connect nor add instances under
//! the name. A client checks the opened pipe's owner before speaking: only the
//! account that created a pipe (or an administrator) can own it, so a pipe
//! another user created first under the predictable name is refused.
//!
//! Named-pipe client acquisition is an immediate operation in Tokio. Expose its
//! ready result as a future so the common async API need not fake a suspension,
//! spawn blocking work, or introduce a new busy-pipe retry policy.
use super::{IdentityPolicy, IpcEndpoint, IpcTransportError, LocalIpcStream, StreamInner};
use std::ffi::c_void;
use std::future::{Ready, ready};
use std::io;
use std::os::windows::io::AsRawHandle as _;
use std::ptr::null_mut;
use switchy_async::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `SDDL_REVISION_1`, the only security descriptor string revision.
const SDDL_REVISION: u32 = 1;

pub(super) fn connect(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Ready<Result<LocalIpcStream, IpcTransportError>> {
    ready(connect_now(endpoint, peer))
}

fn connect_now(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Result<LocalIpcStream, IpcTransportError> {
    if peer != IdentityPolicy::EffectiveUser {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Unix peer policy on non-Unix platform",
        )
        .into());
    }
    if let IpcEndpoint::WindowsNamedPipe(pipe_name) = endpoint {
        let stream = ClientOptions::new().open(pipe_name)?;
        verify_owned_by_current_user(stream.as_raw_handle())?;
        return Ok(LocalIpcStream {
            inner: StreamInner::WindowsClient(stream),
        });
    }
    Err(IpcTransportError::UnsupportedEndpoint)
}

/// Create an instance of `pipe_name` that only the current user may open.
/// `first` claims the name: it fails if any instance already exists.
pub(super) fn create_server(pipe_name: &str, first: bool) -> io::Result<NamedPipeServer> {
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
    // SAFETY: `attributes` and the descriptor it points to outlive the call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                pipe_name,
                std::ptr::from_mut(&mut attributes).cast::<c_void>(),
            )
    }
}

/// Refuse a pipe the current user does not own.
fn verify_owned_by_current_user(pipe: HANDLE) -> io::Result<()> {
    let user = CurrentUser::query()?;
    let mut owner: PSID = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the client handle was opened for reading, which includes
    // READ_CONTROL; every output pointer is valid.
    let error = unsafe {
        GetSecurityInfo(
            pipe,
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
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation,
    };

    #[switchy_async::test]
    async fn unsupported_policy_is_rejected_before_open() {
        let endpoint =
            IpcEndpoint::WindowsNamedPipe(r"\\.\pipe\bmux-nonexistent-policy-test".into());
        let error = connect(&endpoint, IdentityPolicy::Unrestricted)
            .await
            .unwrap_err();
        assert!(
            matches!(error, IpcTransportError::Io(error) if error.kind() == io::ErrorKind::Unsupported)
        );
    }

    #[switchy_async::test]
    async fn server_pipe_is_owned_by_and_private_to_the_current_user() {
        let name = format!(
            r"\\.\pipe\bmux-private-test-{}",
            switchy_uuid::Uuid::new_v4()
        );
        let server = create_server(&name, true).unwrap();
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

        // The owner check admits the pipe this user created.
        let client = ClientOptions::new().open(&name).unwrap();
        verify_owned_by_current_user(client.as_raw_handle()).unwrap();
    }
}
