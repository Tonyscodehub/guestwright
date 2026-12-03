//! The shared memory the host gives us (an IVSHMEM PCI device), through Red
//! Hat's signed IVSHMEM driver from virtio-win: open the device, ask the
//! driver to map its memory into this process.

use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use gw_seamless::surfaces::Surfaces;
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;

/// {df576976-569d-4672-95a0-f57e4ea0b210}: the driver's device interface.
const GUID_DEVINTERFACE_IVSHMEM: GUID = GUID::from_u128(0xdf576976_569d_4672_95a0_f57e4ea0b210);

/// CTL_CODE(FILE_DEVICE_UNKNOWN, 0x802, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_IVSHMEM_REQUEST_MMAP: u32 = (0x22 << 16) | (0x802 << 2);
const IVSHMEM_CACHE_CACHED: u8 = 1;

#[repr(C)]
struct MmapConfig {
    cache_mode: u8,
}

#[repr(C)]
struct Mmap {
    peer_id: u16,
    size: u64,
    ptr: *mut core::ffi::c_void,
    vectors: u16,
}

/// Why there's no shared memory, for the host's log.
pub enum NoShm {
    /// No device with the driver on it (not installed, or no device).
    NoDriver,
    Failed(String),
}

fn device_path() -> Option<Vec<u16>> {
    // SAFETY: SetupAPI calls with our own buffers; the list is destroyed.
    unsafe {
        let set = SetupDiGetClassDevsW(&GUID_DEVINTERFACE_IVSHMEM, null(), null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if set == INVALID_HANDLE_VALUE as HDEVINFO {
            return None;
        }
        let mut data: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
        data.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        let mut out = None;
        if SetupDiEnumDeviceInterfaces(set, null(), &GUID_DEVINTERFACE_IVSHMEM, 0, &mut data) != 0 {
            let mut need = 0u32;
            SetupDiGetDeviceInterfaceDetailW(set, &data, null_mut(), 0, &mut need, null_mut());
            if need >= 8 {
                let mut buf = vec![0u64; need as usize / 8 + 1];
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(set, &data, detail, need, null_mut(), null_mut()) != 0 {
                    let p = (*detail).DevicePath.as_ptr();
                    let mut len = 0;
                    while *p.add(len) != 0 {
                        len += 1;
                    }
                    let mut path: Vec<u16> = std::slice::from_raw_parts(p, len).to_vec();
                    path.push(0);
                    out = Some(path);
                }
            }
        }
        SetupDiDestroyDeviceInfoList(set);
        out
    }
}

/// Map the shared memory (once; it stays mapped while we run).
pub fn open() -> Result<Surfaces, &'static NoShm> {
    static SHM: OnceLock<Result<(usize, usize), NoShm>> = OnceLock::new();
    let r = SHM.get_or_init(|| {
        let Some(path) = device_path() else { return Err(NoShm::NoDriver) };
        // SAFETY: opening the device; the handle is kept for good (closing
        // it would unmap the memory).
        unsafe {
            let h = CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING, 0, null_mut());
            if h == INVALID_HANDLE_VALUE {
                return Err(NoShm::Failed(format!("opening the IVSHMEM device failed (error {})", GetLastError())));
            }
            let config = MmapConfig { cache_mode: IVSHMEM_CACHE_CACHED };
            let mut map = Mmap { peer_id: 0, size: 0, ptr: null_mut(), vectors: 0 };
            let mut got = 0u32;
            let ok = DeviceIoControl(
                h,
                IOCTL_IVSHMEM_REQUEST_MMAP,
                &config as *const MmapConfig as *const _,
                std::mem::size_of::<MmapConfig>() as u32,
                &mut map as *mut Mmap as *mut _,
                std::mem::size_of::<Mmap>() as u32,
                &mut got,
                null_mut(),
            );
            if ok == 0 || map.ptr.is_null() || map.size == 0 {
                CloseHandle(h);
                return Err(NoShm::Failed(format!("mapping the shared memory failed (error {})", GetLastError())));
            }
            Ok((map.ptr as usize, map.size as usize))
        }
    });
    match r {
        // SAFETY: the mapping lasts as long as the process (the handle is never closed).
        Ok((ptr, len)) => Ok(unsafe { Surfaces::new(*ptr as *mut u8, *len) }),
        Err(e) => Err(e),
    }
}
