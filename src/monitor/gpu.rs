//! Pure user-space GPU telemetry:
//! - Primary path: dynamic `nvml.dll` loading (`LoadLibraryW` + `GetProcAddress`, RAII `nvmlShutdown` + `FreeLibrary`).
//! - Fallback path (AMD / Intel / no NVML): `CreateDXGIFactory1` -> `IDXGIAdapter3::QueryVideoMemoryInfo`.

use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;

use tracing::{debug, warn};
use windows::core::{s, w, Interface};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::win32::{to_wide_null, wide_slice_to_string};

const NVML_SUCCESS: i32 = 0;
const NVML_TEMPERATURE_GPU: u32 = 0;
const NVML_DEVICE_NAME_BUF_SIZE: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuBackendKind {
    #[default]
    None,
    Nvml,
    Dxgi,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GpuSample {
    pub backend: GpuBackendKind,
    pub name: Option<String>,
    pub load_percent: Option<f32>,
    pub temp_celsius: Option<f32>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub power_watts: Option<f32>,
    pub fan_percent: Option<u32>,
}

#[repr(C)]
struct NvmlDeviceOpaque {
    _private: [u8; 0],
}

type NvmlDevice = *mut NvmlDeviceOpaque;

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

type NvmlInitFn = unsafe extern "C" fn() -> i32;
type NvmlShutdownFn = unsafe extern "C" fn() -> i32;
type NvmlDeviceGetCountFn = unsafe extern "C" fn(*mut u32) -> i32;
type NvmlDeviceGetHandleByIndexFn = unsafe extern "C" fn(u32, *mut NvmlDevice) -> i32;
type NvmlDeviceGetNameFn = unsafe extern "C" fn(NvmlDevice, *mut c_char, u32) -> i32;
type NvmlDeviceGetUtilizationRatesFn = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> i32;
type NvmlDeviceGetTemperatureFn = unsafe extern "C" fn(NvmlDevice, u32, *mut u32) -> i32;
type NvmlDeviceGetMemoryInfoFn = unsafe extern "C" fn(NvmlDevice, *mut NvmlMemory) -> i32;
type NvmlDeviceGetPowerUsageFn = unsafe extern "C" fn(NvmlDevice, *mut u32) -> i32;
type NvmlDeviceGetFanSpeedFn = unsafe extern "C" fn(NvmlDevice, *mut u32) -> i32;

struct OwnedModule(HMODULE);

impl Drop for OwnedModule {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle came from a successful `LoadLibraryW`.
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}

/// Loads `nvml.dll` from the system search path first, then falls back to
/// `%ProgramFiles%\NVIDIA Corporation\NVSMI\nvml.dll`.
fn load_nvml_library() -> Option<OwnedModule> {
    if let Ok(hmod) = unsafe { LoadLibraryW(w!("nvml.dll")) } {
        if !hmod.is_invalid() {
            return Some(OwnedModule(hmod));
        }
    }

    let program_files = std::env::var_os("ProgramFiles")?;
    let fallback_path = PathBuf::from(program_files)
        .join("NVIDIA Corporation")
        .join("NVSMI")
        .join("nvml.dll");
    let wide = to_wide_null(&fallback_path.to_string_lossy());
    let hmod = unsafe { LoadLibraryW(windows::core::PCWSTR(wide.as_ptr())).ok()? };
    if hmod.is_invalid() {
        return None;
    }
    Some(OwnedModule(hmod))
}

unsafe fn load_symbol<T: Copy>(hmod: HMODULE, name: windows::core::PCSTR) -> Option<T> {
    let proc = GetProcAddress(hmod, name)?;
    let raw = proc as *const c_void;
    if raw.is_null() {
        return None;
    }
    // Caller guarantees `T` matches the exact exported NVML function pointer signature.
    Some(std::mem::transmute_copy::<usize, T>(&(raw as usize)))
}

struct NvmlProvider {
    _module: OwnedModule,
    initialized: bool,
    shutdown_fn: NvmlShutdownFn,
    get_util_fn: NvmlDeviceGetUtilizationRatesFn,
    get_temp_fn: NvmlDeviceGetTemperatureFn,
    get_mem_fn: NvmlDeviceGetMemoryInfoFn,
    get_power_fn: Option<NvmlDeviceGetPowerUsageFn>,
    get_fan_fn: Option<NvmlDeviceGetFanSpeedFn>,
    device: NvmlDevice,
    name: String,
}

// SAFETY: `NvmlProvider` is exclusively owned by a single `MonitorSampler` background thread.
// NVML C API calls are safe to run from that dedicated thread.
unsafe impl Send for NvmlProvider {}

impl Drop for NvmlProvider {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: `nvmlInit` succeeded on this loaded module, and `_module` drops strictly AFTER
            // this `Drop` body returns.
            unsafe {
                let _ = (self.shutdown_fn)();
            }
            self.initialized = false;
        }
    }
}

impl NvmlProvider {
    fn try_init() -> Option<Self> {
        let module = load_nvml_library()?;
        let hmod = module.0;

        let init_fn: NvmlInitFn = unsafe {
            load_symbol(hmod, s!("nvmlInit_v2")).or_else(|| load_symbol(hmod, s!("nvmlInit")))?
        };
        let shutdown_fn: NvmlShutdownFn = unsafe { load_symbol(hmod, s!("nvmlShutdown"))? };
        let get_count_fn: NvmlDeviceGetCountFn = unsafe {
            load_symbol(hmod, s!("nvmlDeviceGetCount_v2"))
                .or_else(|| load_symbol(hmod, s!("nvmlDeviceGetCount")))?
        };
        let get_handle_fn: NvmlDeviceGetHandleByIndexFn = unsafe {
            load_symbol(hmod, s!("nvmlDeviceGetHandleByIndex_v2"))
                .or_else(|| load_symbol(hmod, s!("nvmlDeviceGetHandleByIndex")))?
        };
        let get_name_fn: NvmlDeviceGetNameFn = unsafe { load_symbol(hmod, s!("nvmlDeviceGetName"))? };
        let get_util_fn: NvmlDeviceGetUtilizationRatesFn =
            unsafe { load_symbol(hmod, s!("nvmlDeviceGetUtilizationRates"))? };
        let get_temp_fn: NvmlDeviceGetTemperatureFn =
            unsafe { load_symbol(hmod, s!("nvmlDeviceGetTemperature"))? };
        let get_mem_fn: NvmlDeviceGetMemoryInfoFn =
            unsafe { load_symbol(hmod, s!("nvmlDeviceGetMemoryInfo"))? };
        let get_power_fn: Option<NvmlDeviceGetPowerUsageFn> =
            unsafe { load_symbol(hmod, s!("nvmlDeviceGetPowerUsage")) };
        let get_fan_fn: Option<NvmlDeviceGetFanSpeedFn> =
            unsafe { load_symbol(hmod, s!("nvmlDeviceGetFanSpeed")) };

        let init_rc = unsafe { init_fn() };
        if init_rc != NVML_SUCCESS {
            debug!(rc = init_rc, "nvmlInit failed; falling back to DXGI");
            return None;
        }

        // Guard shutdown even if early device enumeration fails.
        struct InitShutdownGuard {
            shutdown_fn: NvmlShutdownFn,
            armed: bool,
        }
        impl Drop for InitShutdownGuard {
            fn drop(&mut self) {
                if self.armed {
                    unsafe {
                        let _ = (self.shutdown_fn)();
                    }
                }
            }
        }
        let mut init_guard = InitShutdownGuard {
            shutdown_fn,
            armed: true,
        };

        let mut count = 0u32;
        if unsafe { get_count_fn(&mut count) } != NVML_SUCCESS || count == 0 {
            debug!(count, "NVML reported zero NVIDIA devices; falling back to DXGI");
            return None;
        }

        let mut best_device: NvmlDevice = std::ptr::null_mut();
        let mut best_vram_total = 0u64;
        for idx in 0..count {
            let mut handle: NvmlDevice = std::ptr::null_mut();
            if unsafe { get_handle_fn(idx, &mut handle) } != NVML_SUCCESS || handle.is_null() {
                continue;
            }
            let mut mem = NvmlMemory::default();
            let total = if unsafe { get_mem_fn(handle, &mut mem) } == NVML_SUCCESS {
                mem.total
            } else {
                0
            };
            if best_device.is_null() || total > best_vram_total {
                best_device = handle;
                best_vram_total = total;
            }
        }

        if best_device.is_null() {
            return None;
        }

        let mut name_buf = [0u8; NVML_DEVICE_NAME_BUF_SIZE];
        let name = if unsafe {
            get_name_fn(
                best_device,
                name_buf.as_mut_ptr().cast::<c_char>(),
                name_buf.len() as u32,
            )
        } == NVML_SUCCESS
        {
            let cstr = unsafe { CStr::from_ptr(name_buf.as_ptr().cast::<c_char>()) };
            cstr.to_string_lossy().trim().to_string()
        } else {
            "NVIDIA GPU".to_string()
        };

        // Transfer nvmlShutdown responsibility to `NvmlProvider`.
        init_guard.armed = false;
        debug!(gpu = %name, count, "Initialized NVML GPU monitor");

        Some(Self {
            _module: module,
            initialized: true,
            shutdown_fn,
            get_util_fn,
            get_temp_fn,
            get_mem_fn,
            get_power_fn,
            get_fan_fn,
            device: best_device,
            name,
        })
    }

    fn sample(&self) -> GpuSample {
        let mut util = NvmlUtilization::default();
        let load_percent = if unsafe { (self.get_util_fn)(self.device, &mut util) } == NVML_SUCCESS {
            Some((util.gpu as f32).clamp(0.0, 100.0))
        } else {
            None
        };

        let mut temp_c = 0u32;
        let temp_celsius = if unsafe { (self.get_temp_fn)(self.device, NVML_TEMPERATURE_GPU, &mut temp_c) }
            == NVML_SUCCESS
        {
            Some(temp_c as f32)
        } else {
            None
        };

        let mut mem = NvmlMemory::default();
        let (vram_used_bytes, vram_total_bytes) =
            if unsafe { (self.get_mem_fn)(self.device, &mut mem) } == NVML_SUCCESS {
                (Some(mem.used), Some(mem.total))
            } else {
                (None, None)
            };

        let power_watts = self.get_power_fn.and_then(|f| {
            let mut mw = 0u32;
            if unsafe { f(self.device, &mut mw) } == NVML_SUCCESS {
                Some(mw as f32 / 1000.0)
            } else {
                None
            }
        });

        let fan_percent = self.get_fan_fn.and_then(|f| {
            let mut fan = 0u32;
            if unsafe { f(self.device, &mut fan) } == NVML_SUCCESS {
                Some(fan.min(100))
            } else {
                None
            }
        });

        GpuSample {
            backend: GpuBackendKind::Nvml,
            name: Some(self.name.clone()),
            load_percent,
            temp_celsius,
            vram_used_bytes,
            vram_total_bytes,
            power_watts,
            fan_percent,
        }
    }
}

struct DxgiProvider {
    adapter: IDXGIAdapter3,
    name: String,
    dedicated_vram_bytes: u64,
}

impl DxgiProvider {
    fn try_init() -> Option<Self> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
        let mut best: Option<(IDXGIAdapter3, String, u64)> = None;
        let mut idx = 0u32;

        while let Ok(adapter1) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            let Ok(desc) = (unsafe { adapter1.GetDesc1() }) else {
                continue;
            };
            if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                continue;
            }
            let Ok(adapter3) = adapter1.cast::<IDXGIAdapter3>() else {
                continue;
            };
            let dedicated = desc.DedicatedVideoMemory as u64;
            let replace = match &best {
                None => true,
                Some((_, _, best_mem)) => dedicated > *best_mem,
            };
            if replace {
                let name = wide_slice_to_string(&desc.Description).trim().to_string();
                best = Some((
                    adapter3,
                    if name.is_empty() {
                        "GPU".to_string()
                    } else {
                        name
                    },
                    dedicated,
                ));
            }
        }

        let (adapter, name, dedicated_vram_bytes) = best?;
        debug!(gpu = %name, dedicated_vram_bytes, "Initialized DXGI fallback GPU monitor");
        Some(Self {
            adapter,
            name,
            dedicated_vram_bytes,
        })
    }

    fn sample(&self) -> GpuSample {
        let mut mem_info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let (vram_used_bytes, vram_total_bytes) = match unsafe {
            self.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut mem_info)
        } {
            Ok(()) => {
                let total = if self.dedicated_vram_bytes > 0 {
                    self.dedicated_vram_bytes
                } else {
                    mem_info.Budget
                };
                (Some(mem_info.CurrentUsage), Some(total))
            }
            Err(err) => {
                warn!(error = %err, "DXGI QueryVideoMemoryInfo failed");
                (None, None)
            }
        };

        GpuSample {
            backend: GpuBackendKind::Dxgi,
            name: Some(self.name.clone()),
            load_percent: None,
            temp_celsius: None,
            vram_used_bytes,
            vram_total_bytes,
            power_watts: None,
            fan_percent: None,
        }
    }
}

enum GpuBackend {
    Nvml(NvmlProvider),
    Dxgi(DxgiProvider),
    Unavailable,
}

/// Unified GPU monitor preferring NVML and softly falling back to DXGI.
pub struct GpuMonitor {
    backend: GpuBackend,
}

impl GpuMonitor {
    pub fn init() -> Self {
        if let Some(nvml) = NvmlProvider::try_init() {
            return Self {
                backend: GpuBackend::Nvml(nvml),
            };
        }
        if let Some(dxgi) = DxgiProvider::try_init() {
            return Self {
                backend: GpuBackend::Dxgi(dxgi),
            };
        }
        Self {
            backend: GpuBackend::Unavailable,
        }
    }

    pub fn backend_kind(&self) -> GpuBackendKind {
        match &self.backend {
            GpuBackend::Nvml(_) => GpuBackendKind::Nvml,
            GpuBackend::Dxgi(_) => GpuBackendKind::Dxgi,
            GpuBackend::Unavailable => GpuBackendKind::None,
        }
    }

    pub fn adapter_name(&self) -> Option<&str> {
        match &self.backend {
            GpuBackend::Nvml(p) => Some(&p.name),
            GpuBackend::Dxgi(p) => Some(&p.name),
            GpuBackend::Unavailable => None,
        }
    }

    pub fn sample(&self) -> GpuSample {
        match &self.backend {
            GpuBackend::Nvml(p) => p.sample(),
            GpuBackend::Dxgi(p) => p.sample(),
            GpuBackend::Unavailable => GpuSample::default(),
        }
    }
}
