//! The two driver libraries: NVML reads the load, NvAPI forces the state.
//!
//! NVML has no call for a Pascal card that lowers the memory clock under a
//! live CUDA context. `NvAPI_GPU_SetForcePstate` does, but NVIDIA does not
//! document it; the id and the signature come from nvidia-pstated. A driver
//! without it makes `open` fail and leaves the card as it was.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

use anyhow::{Context, Result, bail};
use libloading::Library;

use crate::policy::State;

type NvmlDevice = *mut c_void;
type GpuHandle = *mut c_void;
type QueryInterface = unsafe extern "C" fn(c_uint) -> *const c_void;
type SetForcePstate = unsafe extern "C" fn(GpuHandle, c_uint, c_uint) -> c_int;
type Utilization = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> c_int;

const NVAPI_INITIALIZE: c_uint = 0x0150_e828;
const NVAPI_ENUM_PHYSICAL_GPUS: c_uint = 0xe5ac_921f;
const NVAPI_SET_FORCE_PSTATE: c_uint = 0x025b_fb10;
const NVAPI_MAX_PHYSICAL_GPUS: usize = 64;
const PSTATE_SAVING: c_uint = 8;
/// Past the last real state: the driver chooses again.
const PSTATE_AUTO: c_uint = 16;

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

pub struct Gpu {
    device: NvmlDevice,
    handle: GpuHandle,
    utilization: Utilization,
    set_force_pstate: SetForcePstate,
    // The pointers above live in these libraries: keep them loaded.
    nvml: Library,
    _nvapi: Library,
}

impl Gpu {
    /// Opens the only card of the host. With several cards the two libraries
    /// may number them differently, so that case is refused, not guessed.
    pub fn open() -> Result<Self> {
        // SAFETY: both are NVIDIA driver libraries; the symbol types follow
        // nvml.h and nvapi.h, every status is checked before a result is used,
        // and the output buffers have the sizes the headers require.
        unsafe {
            let nvml = Library::new("libnvidia-ml.so.1").context("loading NVML")?;
            let init = *nvml.get::<unsafe extern "C" fn() -> c_int>(b"nvmlInit_v2\0")?;
            nvml_check(&nvml, "nvmlInit", init())?;
            let get_count = *nvml
                .get::<unsafe extern "C" fn(*mut c_uint) -> c_int>(b"nvmlDeviceGetCount_v2\0")?;
            let mut count: c_uint = 0;
            nvml_check(&nvml, "nvmlDeviceGetCount", get_count(&mut count))?;
            let get_device = *nvml.get::<unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int>(
                b"nvmlDeviceGetHandleByIndex_v2\0",
            )?;
            let mut device: NvmlDevice = std::ptr::null_mut();
            nvml_check(
                &nvml,
                "nvmlDeviceGetHandleByIndex",
                get_device(0, &mut device),
            )?;
            let utilization = *nvml.get::<Utilization>(b"nvmlDeviceGetUtilizationRates\0")?;

            let nvapi = Library::new("libnvidia-api.so.1").context("loading NvAPI")?;
            let query = *nvapi.get::<QueryInterface>(b"nvapi_QueryInterface\0")?;
            let initialize: unsafe extern "C" fn() -> c_int =
                std::mem::transmute(interface(query, NVAPI_INITIALIZE)?);
            nvapi_check("NvAPI_Initialize", initialize())?;
            let enumerate: unsafe extern "C" fn(*mut GpuHandle, *mut c_uint) -> c_int =
                std::mem::transmute(interface(query, NVAPI_ENUM_PHYSICAL_GPUS)?);
            let mut handles: [GpuHandle; NVAPI_MAX_PHYSICAL_GPUS] =
                [std::ptr::null_mut(); NVAPI_MAX_PHYSICAL_GPUS];
            let mut handle_count: c_uint = 0;
            nvapi_check(
                "NvAPI_EnumPhysicalGPUs",
                enumerate(handles.as_mut_ptr(), &mut handle_count),
            )?;
            if count != 1 || handle_count != 1 {
                bail!("expected one card, NVML sees {count} and NvAPI {handle_count}");
            }
            let set_force_pstate: SetForcePstate =
                std::mem::transmute(interface(query, NVAPI_SET_FORCE_PSTATE)?);

            Ok(Self {
                device,
                handle: handles[0],
                utilization,
                set_force_pstate,
                nvml,
                _nvapi: nvapi,
            })
        }
    }

    /// GPU load in percent over the driver's last sample.
    pub fn utilization(&self) -> Result<u32> {
        let mut rates = NvmlUtilization::default();
        // SAFETY: `device` came from NVML, the library is still loaded.
        unsafe {
            let status = (self.utilization)(self.device, &mut rates);
            nvml_check(&self.nvml, "nvmlDeviceGetUtilizationRates", status)?;
        }
        Ok(rates.gpu)
    }

    pub fn set(&self, state: State) -> Result<()> {
        let pstate = match state {
            State::Auto => PSTATE_AUTO,
            State::Saving => PSTATE_SAVING,
        };
        // SAFETY: `handle` came from NvAPI, the library is still loaded.
        nvapi_check("NvAPI_GPU_SetForcePstate", unsafe {
            (self.set_force_pstate)(self.handle, pstate, 0)
        })
    }
}

unsafe fn interface(query: QueryInterface, id: c_uint) -> Result<*const c_void> {
    // SAFETY: the caller passes the function exported by the loaded library.
    let pointer = unsafe { query(id) };
    if pointer.is_null() {
        bail!("this driver has no NvAPI function {id:#010x}");
    }
    Ok(pointer)
}

fn nvapi_check(call: &str, status: c_int) -> Result<()> {
    if status != 0 {
        bail!("{call} failed with NvAPI status {status}");
    }
    Ok(())
}

unsafe fn nvml_check(nvml: &Library, call: &str, status: c_int) -> Result<()> {
    if status == 0 {
        return Ok(());
    }
    // SAFETY: nvmlErrorString returns a static string for any status.
    let text = unsafe {
        nvml.get::<unsafe extern "C" fn(c_int) -> *const c_char>(b"nvmlErrorString\0")
            .map(|describe| {
                CStr::from_ptr(describe(status))
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_default()
    };
    bail!("{call} failed: {text} ({status})")
}
