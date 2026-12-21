//! Reading a loaded plugin's shared descriptor, which the packager does once,
//! at build time, to evaluate the metadata it then compiles into the record.
//!
//! This mirrors the SDK's frozen descriptor layout (`bmux_plugin_sdk::abi`):
//! a size/version header, descriptor capabilities and the operation table,
//! followed in version 3 by `declarations` and, with host wake v1, by
//! `read_wake`. Loading trusted native code can run its initializers; this is
//! not a sandbox and is never used on discovery candidates.

use std::ffi::c_void;

/// Descriptor capabilities each shared ABI version requires at minimum.
const REQUIRED_CAPABILITIES: [(u32, u64); 2] = [(2, 15), (3, 31)];
/// The packaging profiles the packager publishes, by ABI version (kept in step
/// with `scripts/package-plugin.py` and `bmux_plugin::installed`).
pub const SUPPORTED_CAPABILITIES: [(u32, &[u64]); 2] = [
    (2, &[15]),
    (
        3,
        &[31, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767],
    ),
];
const CAP_HOST_WAKE_V1: u64 = 2048;
/// Metadata above this is refused (the descriptor's buffer limit).
const MAX_METADATA: usize = 1024 * 1024;
/// `BUFFER_TOO_SMALL`: the status a sizing call returns.
const BUFFER_TOO_SMALL: i32 = 3;

type MetadataFn = unsafe extern "C" fn(*mut u8, usize, *mut usize) -> i32;

/// The frozen version 2 prefix.
#[repr(C)]
struct Descriptor {
    size: u32,
    version: u32,
    capabilities: u64,
    start_scoped: *const c_void,
    metadata: Option<MetadataFn>,
    create: *const c_void,
    destroy: *const c_void,
    start: *const c_void,
    read: *const c_void,
    cancel: *const c_void,
    ack: *const c_void,
}

#[repr(C)]
struct DescriptorV3 {
    base: Descriptor,
    declarations: *const c_void,
}

#[repr(C)]
struct DescriptorV3HostWake {
    base: DescriptorV3,
    read_wake: *const c_void,
}

/// What the descriptor reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// Shared ABI version.
    pub abi_version: u32,
    /// Descriptor capabilities.
    pub capabilities: u64,
    /// The metadata JSON the `metadata` operation returns.
    pub metadata: Vec<u8>,
}

/// Whether `capabilities` is a published profile of ABI `version`.
#[must_use]
pub fn supported_profile(version: u32, capabilities: u64) -> bool {
    SUPPORTED_CAPABILITIES
        .iter()
        .any(|(abi, profiles)| *abi == version && profiles.contains(&capabilities))
}

/// Validate the descriptor at `descriptor` and read its metadata.
///
/// # Errors
/// Returns a description of the first violation: a null or undersized
/// descriptor, an unsupported version or capability profile, a missing
/// operation, or failed, empty or oversized metadata.
///
/// # Safety
/// `descriptor` must be null or point to a descriptor whose header is
/// readable, and readable for the size that header declares, with function
/// pointers that follow the SDK's ABI.
pub unsafe fn observe_descriptor(descriptor: *const c_void) -> Result<Observation, String> {
    if descriptor.is_null() {
        return Err("null shared ABI descriptor".into());
    }
    // SAFETY: the caller guarantees the header is readable.
    let (size, version) = unsafe {
        let header = descriptor.cast::<u32>();
        (header.read_unaligned(), header.add(1).read_unaligned())
    };
    let Some(required) = REQUIRED_CAPABILITIES
        .iter()
        .find(|(abi, _)| *abi == version)
        .map(|(_, required)| *required)
    else {
        return Err("unsupported shared ABI descriptor version/size".into());
    };
    let minimum = if version == 3 {
        size_of::<DescriptorV3>()
    } else {
        size_of::<Descriptor>()
    };
    if (size as usize) < minimum {
        return Err("unsupported shared ABI descriptor version/size".into());
    }
    // SAFETY: the declared size covers the structure read.
    let base = unsafe { &*descriptor.cast::<Descriptor>() };
    if !supported_profile(version, base.capabilities) || base.capabilities & required != required {
        return Err("shared descriptor capabilities do not match the negotiated ABI".into());
    }
    if base.capabilities & CAP_HOST_WAKE_V1 != 0 {
        // SAFETY: only read once the declared size covers the tail.
        let complete = (size as usize) >= size_of::<DescriptorV3HostWake>()
            && !unsafe { &*descriptor.cast::<DescriptorV3HostWake>() }
                .read_wake
                .is_null();
        if !complete {
            return Err(
                "host wake capability requires the complete read_wake descriptor tail".into(),
            );
        }
    }
    // SAFETY: version 3 descriptors are at least `DescriptorV3` (checked above).
    if version == 3
        && unsafe { &*descriptor.cast::<DescriptorV3>() }
            .declarations
            .is_null()
    {
        return Err("incomplete shared ABI declarations operation".into());
    }
    let operations = [
        base.start_scoped,
        base.create,
        base.destroy,
        base.start,
        base.read,
        base.cancel,
        base.ack,
    ];
    let Some(metadata) = base
        .metadata
        .filter(|_| operations.iter().all(|op| !op.is_null()))
    else {
        return Err("incomplete shared ABI operation table".into());
    };
    let mut required_len = 0usize;
    // SAFETY: a sizing call with no buffer, per the SDK's bounded metadata operation.
    let status = unsafe { metadata(std::ptr::null_mut(), 0, &raw mut required_len) };
    if status != BUFFER_TOO_SMALL || required_len == 0 || required_len > MAX_METADATA {
        return Err("invalid or oversized shared metadata".into());
    }
    let mut buffer = vec![0u8; required_len];
    let capacity = buffer.len();
    let mut written = 0usize;
    // SAFETY: `buffer` is writable for `capacity` bytes.
    let status = unsafe { metadata(buffer.as_mut_ptr(), capacity, &raw mut written) };
    if status != 0 || written == 0 || written > capacity {
        return Err("shared metadata retrieval failed".into());
    }
    buffer.truncate(written);
    Ok(Observation {
        abi_version: version,
        capabilities: base.capabilities,
        metadata: buffer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: &[u8] = br#"{"plugin_id":"example"}"#;

    unsafe extern "C" fn metadata(out: *mut u8, capacity: usize, length: *mut usize) -> i32 {
        unsafe { *length = PAYLOAD.len() };
        if capacity < PAYLOAD.len() {
            return BUFFER_TOO_SMALL;
        }
        unsafe { std::ptr::copy_nonoverlapping(PAYLOAD.as_ptr(), out, PAYLOAD.len()) };
        0
    }

    unsafe extern "C" fn failing(_: *mut u8, _: usize, length: *mut usize) -> i32 {
        unsafe { *length = 4 };
        9
    }

    const OP: *const c_void = std::ptr::dangling();

    fn descriptor(version: u32, capabilities: u64) -> DescriptorV3HostWake {
        DescriptorV3HostWake {
            base: DescriptorV3 {
                base: Descriptor {
                    size: u32::try_from(size_of::<DescriptorV3HostWake>()).unwrap(),
                    version,
                    capabilities,
                    start_scoped: OP,
                    metadata: Some(metadata),
                    create: OP,
                    destroy: OP,
                    start: OP,
                    read: OP,
                    cancel: OP,
                    ack: OP,
                },
                declarations: OP,
            },
            read_wake: OP,
        }
    }

    fn observe(table: &DescriptorV3HostWake) -> Result<Observation, String> {
        unsafe { observe_descriptor(std::ptr::from_ref(table).cast()) }
    }

    #[test]
    fn every_published_profile_is_observed() {
        for (version, profiles) in SUPPORTED_CAPABILITIES {
            for capabilities in profiles {
                let observed = observe(&descriptor(version, *capabilities)).unwrap();
                assert_eq!(observed.abi_version, version);
                assert_eq!(observed.capabilities, *capabilities);
                assert_eq!(observed.metadata, PAYLOAD);
            }
        }
    }

    #[test]
    fn unknown_versions_sizes_and_profiles_are_rejected() {
        assert!(observe(&descriptor(4, 31)).is_err());
        assert!(observe(&descriptor(3, 63)).is_err());
        assert!(observe(&descriptor(3, 15)).is_err());
        let mut small = descriptor(3, 31);
        small.base.base.size = u32::try_from(size_of::<Descriptor>()).unwrap();
        assert!(observe(&small).is_err());
        assert!(unsafe { observe_descriptor(std::ptr::null()) }.is_err());
    }

    #[test]
    fn host_wake_requires_the_read_wake_tail() {
        let mut table = descriptor(3, 4095);
        table.read_wake = std::ptr::null();
        assert!(observe(&table).is_err());
        let mut table = descriptor(3, 4095);
        table.base.base.size = u32::try_from(size_of::<DescriptorV3>()).unwrap();
        assert!(observe(&table).is_err());
        // Without the capability the tail is not read.
        let mut table = descriptor(3, 2047);
        table.base.base.size = u32::try_from(size_of::<DescriptorV3>()).unwrap();
        assert!(observe(&table).is_ok());
    }

    #[test]
    fn missing_operations_and_failed_metadata_are_rejected() {
        let mut table = descriptor(3, 31);
        table.base.declarations = std::ptr::null();
        assert!(observe(&table).is_err());
        let mut table = descriptor(3, 31);
        table.base.base.cancel = std::ptr::null();
        assert!(observe(&table).is_err());
        let mut table = descriptor(3, 31);
        table.base.base.metadata = None;
        assert!(observe(&table).is_err());
        let mut table = descriptor(3, 31);
        table.base.base.metadata = Some(failing);
        assert!(observe(&table).is_err());
    }
}
