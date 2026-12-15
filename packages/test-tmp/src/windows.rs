//! Owner-only directories on Windows.
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `SDDL_REVISION_1`, the only security descriptor string revision.
const SDDL_REVISION: u32 = 1;

/// Creates `path` owned by the current user, with a protected DACL (no entries
/// inherited from its parent) granting only that user full access, inherited by the
/// files and directories created in it.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    let user = CurrentUser::query()?;
    let sid = user.sid_string()?;
    let sddl: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;{sid})")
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
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "embedded NUL in directory path",
        ));
    }
    name.push(0);
    // SAFETY: the path is NUL-terminated and the attributes and the descriptor they
    // point to live through the call.
    if unsafe { CreateDirectoryW(name.as_ptr(), &raw const attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The current process's user, as its token reports it.
struct CurrentUser(Vec<usize>);

impl CurrentUser {
    fn query() -> io::Result<Self> {
        let mut raw: HANDLE = null_mut();
        // SAFETY: the current-process pseudo-handle is always valid and `raw` is a
        // valid output.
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
        let mut buffer = vec![
            0_usize;
            usize::try_from(size)
                .map_err(io::Error::other)?
                .div_ceil(size_of::<usize>())
        ];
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
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, OWNER_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    /// Every entry of `path`'s DACL grants the current user, who owns it when
    /// `owned` (what is created inside takes the token's default owner, which for an
    /// elevated administrator is the Administrators group).
    fn assert_owner_only(path: &Path, owned: bool) {
        let user = CurrentUser::query().unwrap();
        let directory = std::fs::OpenOptions::new()
            .access_mode(0x0002_0000 /* READ_CONTROL */)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap();
        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: the handle is open with READ_CONTROL; every output is valid.
        let error = unsafe {
            GetSecurityInfo(
                directory.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &raw mut owner,
                null_mut(),
                &raw mut dacl,
                null_mut(),
                &raw mut descriptor,
            )
        };
        assert_eq!(error, 0, "read {}'s security", path.display());
        let _descriptor = LocalAllocation(descriptor);
        assert!(!owner.is_null() && !dacl.is_null());
        // SAFETY: both SIDs are valid while `user` and `_descriptor` live.
        if owned {
            assert_ne!(
                unsafe { EqualSid(owner, user.sid()) },
                0,
                "owned by the user"
            );
        }
        let mut information: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `dacl` is valid and `information` is a correctly sized output.
        assert_ne!(
            unsafe {
                GetAclInformation(
                    dacl,
                    std::ptr::from_mut(&mut information).cast(),
                    u32::try_from(size_of::<ACL_SIZE_INFORMATION>()).unwrap(),
                    AclSizeInformation,
                )
            },
            0
        );
        assert!(information.AceCount > 0, "{} has entries", path.display());
        for index in 0..information.AceCount {
            let mut ace = null_mut();
            // SAFETY: `index` is below the ACL's entry count.
            assert_ne!(unsafe { GetAce(dacl, index, &raw mut ace) }, 0);
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: GetAce returned a valid entry; the SID follows its header.
            unsafe {
                assert_eq!((*ace).Header.AceType, 0, "an access-allowed entry");
                let grantee = std::ptr::addr_of!((*ace).SidStart).cast_mut().cast();
                assert_ne!(EqualSid(grantee, user.sid()), 0, "granted only to the user");
            }
        }
    }

    #[test]
    fn a_private_directory_and_its_contents_grant_only_the_user() {
        let root = crate::FixtureDir::create(&format!(
            "bmux-test-tmp-acl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
        .unwrap();
        assert_owner_only(root.path(), true);
        let child = root.path().join("child");
        std::fs::create_dir(&child).unwrap();
        assert_owner_only(&child, false);
        root.remove().unwrap();
    }
}
