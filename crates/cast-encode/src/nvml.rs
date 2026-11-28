//! NVIDIA's management library, read for the GPU's use and memory (the engine's stats, the app's Performance page).

/// NVIDIA's management library (loaded at run time): the GPU's and its encoder's utilisation.
pub struct Nvml {
    _lib: libloading::Library,
    device: *mut std::ffi::c_void,
    utilization: unsafe extern "C" fn(*mut std::ffi::c_void, *mut [u32; 2]) -> i32,
    encoder: unsafe extern "C" fn(*mut std::ffi::c_void, *mut u32, *mut u32) -> i32,
    /// `nvmlDeviceGetMemoryInfo`: {total, free, used} bytes.
    memory: Option<unsafe extern "C" fn(*mut std::ffi::c_void, *mut [u64; 3]) -> i32>,
    /// The GPU's marketing name.
    pub name: String,
}

// SAFETY: NVML is thread-safe (documented); the device handle is an opaque, immutable pointer.
unsafe impl Send for Nvml {}
// SAFETY: as above.
unsafe impl Sync for Nvml {}

impl Nvml {
    pub fn open() -> Option<Nvml> {
        type Init = unsafe extern "C" fn() -> i32;
        type ByIndex = unsafe extern "C" fn(u32, *mut *mut std::ffi::c_void) -> i32;
        // SAFETY: NVML supports dlopen (nvidia-smi does it).
        let lib = unsafe { libloading::Library::new("libnvidia-ml.so.1") }.ok()?;
        // SAFETY: nvml.h's functions with their exact signatures.
        unsafe {
            let init = *lib.get::<Init>(b"nvmlInit_v2\0").ok()?;
            let by_index = *lib.get::<ByIndex>(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?;
            let utilization = *lib.get(b"nvmlDeviceGetUtilizationRates\0").ok()?;
            let encoder = *lib.get(b"nvmlDeviceGetEncoderUtilization\0").ok()?;
            let memory = lib.get(b"nvmlDeviceGetMemoryInfo\0").ok().map(|f| *f);
            type Name = unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_char, u32) -> i32;
            let name_fn = lib.get::<Name>(b"nvmlDeviceGetName\0").ok().map(|f| *f);
            if init() != 0 {
                return None;
            }
            let mut device = std::ptr::null_mut();
            if by_index(0, &mut device) != 0 {
                return None;
            }
            let mut buf = [0 as std::ffi::c_char; 96];
            let name = match name_fn {
                Some(f) if f(device, buf.as_mut_ptr(), buf.len() as u32) == 0 => {
                    std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
                }
                _ => String::new(),
            };
            Some(Nvml { _lib: lib, device, utilization, encoder, memory, name })
        }
    }

    /// (GPU %, encoder %) over NVML's last sampling period.
    pub fn sample(&self) -> (Option<u32>, Option<u32>) {
        let mut u = [0u32; 2];
        let (mut e, mut period) = (0u32, 0u32);
        // SAFETY: the device handle is valid; the outputs are written.
        let gpu = (unsafe { (self.utilization)(self.device, &mut u) } == 0).then_some(u[0]);
        // SAFETY: as above.
        let enc = (unsafe { (self.encoder)(self.device, &mut e, &mut period) } == 0).then_some(e);
        (gpu, enc)
    }

    /// (used, total) bytes of the GPU's memory, when the driver says.
    pub fn memory(&self) -> Option<(u64, u64)> {
        let f = self.memory?;
        let mut m = [0u64; 3];
        // SAFETY: the device handle is valid; nvmlMemory_t is three unsigned long longs {total, free, used}.
        (unsafe { f(self.device, &mut m) } == 0).then_some((m[2], m[0]))
    }
}
