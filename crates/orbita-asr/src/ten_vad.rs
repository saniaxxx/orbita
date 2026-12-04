//! Runtime FFI to the TEN VAD C library (`libten_vad.so`).
//!
//! qsg-asr uses the `ten_vad` Python package, which is a thin `ctypes` wrapper
//! around four C entry points. We load the same shared object with
//! `libloading` so a build does not depend on the native library, and a
//! missing library fails at startup with a readable error instead of a linker
//! failure. The C API (confirmed against `ten_vad` 1.0.6.10 / native 2.1.0):
//!
//! ```c
//! int  ten_vad_create(void **handle, size_t hop_size, float threshold);
//! int  ten_vad_process(void *handle, const int16_t *audio, size_t hop_size,
//!                      float *out_probability, int32_t *out_flag);
//! int  ten_vad_destroy(void **handle);
//! const char *ten_vad_get_version(void);
//! ```
//!
//! TEN VAD is Apache-2.0 with additional conditions and is not vendored in
//! this repository. `TEN_VAD_LIB` points at the shared object; on the stand
//! the same file ships in the `ten_vad` Python package:
//! `/opt/qsg/venv/lib/python3.13/site-packages/ten_vad/lib/Linux/x64/libten_vad.so`.
//! On Linux the library needs `libc++.so.1`/`libc++abi.so.1` (Debian package
//! `libc++1`); the dynamic loader resolves them from the library's `NEEDED`
//! entries.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::fmt;
use std::path::{Path, PathBuf};

use libloading::{Library, Symbol};

use crate::vad::{HOP_SIZE, VadDetector};

type CreateFn = unsafe extern "C" fn(*mut *mut c_void, usize, f32) -> c_int;
type DestroyFn = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type ProcessFn = unsafe extern "C" fn(*mut c_void, *const i16, usize, *mut f32, *mut i32) -> c_int;
type VersionFn = unsafe extern "C" fn() -> *const c_char;

#[derive(Debug, Clone)]
pub struct TenVadError {
    message: String,
}

impl TenVadError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for TenVadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TenVadError {}

/// A loaded TEN VAD shared object. One instance is shared by all sessions;
/// each session gets its own [`TenVad`] handle.
pub struct TenVadLibrary {
    path: PathBuf,
    version: Option<String>,
    create: CreateFn,
    destroy: DestroyFn,
    process: ProcessFn,
    // Function pointers point into the library; keep it alive for the life of
    // this value. `Library` is not dropped until the last `Arc` is gone.
    _library: Library,
}

// SAFETY: `Library` is immutable after construction and the function pointers
// are plain code addresses. Native TEN VAD keeps per-handle state only.
unsafe impl Send for TenVadLibrary {}
unsafe impl Sync for TenVadLibrary {}

impl TenVadLibrary {
    /// Load `libten_vad.so`.
    ///
    /// `explicit_path` (from `TEN_VAD_LIB`) wins. Without it the loader tries
    /// the dynamic loader's search path and the known `ten_vad` Python
    /// package locations.
    pub fn load(explicit_path: Option<&str>) -> Result<Self, TenVadError> {
        let candidates = match explicit_path {
            Some(path) if !path.trim().is_empty() => vec![PathBuf::from(path.trim())],
            _ => default_candidates(),
        };

        let mut errors = Vec::new();
        for candidate in candidates {
            match Self::load_path(&candidate) {
                Ok(library) => return Ok(library),
                Err(error) => errors.push(format!("{}: {error}", candidate.display())),
            }
        }

        Err(TenVadError::new(format!(
            "TEN VAD library not found. Set TEN_VAD_LIB to libten_vad.so \
             (the ten_vad Python package ships it at \
             <site-packages>/ten_vad/lib/Linux/x64/libten_vad.so). Tried: {}",
            errors.join("; ")
        )))
    }

    fn load_path(path: &Path) -> Result<Self, TenVadError> {
        // A directory is a common configuration mistake: accept it and look
        // for the platform file name inside.
        let path = if path.is_dir() {
            path.join(native_file_name())
        } else {
            path.to_path_buf()
        };

        // SAFETY: `Library::new` runs the platform dynamic loader on a path we
        // were explicitly asked to load. Symbols are validated below.
        let library = unsafe { Library::new(&path) }.map_err(|error| {
            TenVadError::new(format!("cannot load {}: {error}", path.display()))
        })?;

        // SAFETY: signatures mirror the C header shown in the module docs.
        let create: CreateFn = unsafe { *load_symbol(&library, b"ten_vad_create\0")? };
        let destroy: DestroyFn = unsafe { *load_symbol(&library, b"ten_vad_destroy\0")? };
        let process: ProcessFn = unsafe { *load_symbol(&library, b"ten_vad_process\0")? };

        // SAFETY: optional symbol, present since native TEN VAD 2.1.0.
        let version = unsafe {
            library
                .get::<VersionFn>(b"ten_vad_get_version\0")
                .ok()
                .and_then(|symbol| {
                    let pointer = symbol();
                    if pointer.is_null() {
                        None
                    } else {
                        Some(CStr::from_ptr(pointer).to_string_lossy().into_owned())
                    }
                })
        };

        Ok(Self {
            path,
            version,
            create,
            destroy,
            process,
            _library: library,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn create_detector(&self, threshold: f32) -> Result<TenVad, TenVadError> {
        let mut detector = TenVad::new(self.create, self.destroy, self.process, threshold)?;
        detector.set_path(&self.path);
        Ok(detector)
    }
}

// SAFETY: `Symbol` is a small wrapper over the resolved code address.
unsafe fn load_symbol<'library, T>(
    library: &'library Library,
    name: &[u8],
) -> Result<Symbol<'library, T>, TenVadError> {
    // SAFETY: callers pass the exact C symbol names and matching types.
    unsafe { library.get::<T>(name) }.map_err(|error| {
        TenVadError::new(format!(
            "missing symbol {}: {error}",
            String::from_utf8_lossy(name).trim_end_matches('\0')
        ))
    })
}

/// One TEN VAD inference handle. It is stateful: frames must be fed
/// sequentially in 256-sample hops, exactly like the Python wrapper.
pub struct TenVad {
    handle: *mut c_void,
    destroy: DestroyFn,
    process: ProcessFn,
    path: PathBuf,
}

// SAFETY: a handle is owned by one session and never used concurrently.
unsafe impl Send for TenVad {}

impl TenVad {
    fn new(
        create: CreateFn,
        destroy: DestroyFn,
        process: ProcessFn,
        threshold: f32,
    ) -> Result<Self, TenVadError> {
        if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
            return Err(TenVadError::new(format!(
                "TEN VAD threshold must be between 0 and 1, got {threshold}"
            )));
        }

        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: `handle` is a valid out-pointer for one pointer value.
        let result = unsafe { create(&mut handle, HOP_SIZE, threshold) };
        if result != 0 || handle.is_null() {
            return Err(TenVadError::new(format!(
                "ten_vad_create failed with code {result}"
            )));
        }

        Ok(Self {
            handle,
            destroy,
            process,
            path: PathBuf::new(),
        })
    }

    fn set_path(&mut self, path: &Path) {
        self.path = path.to_path_buf();
    }
}

impl Drop for TenVad {
    fn drop(&mut self) {
        if self.handle.is_null() {
            return;
        }
        // SAFETY: the handle was created by `ten_vad_create` and is destroyed
        // exactly once here.
        let result = unsafe { (self.destroy)(&mut self.handle) };
        if result != 0 {
            tracing::warn!(code = result, "ten_vad_destroy failed");
        }
        self.handle = std::ptr::null_mut();
    }
}

impl VadDetector for TenVad {
    fn process(&mut self, frame: &[i16]) -> (f32, bool) {
        if self.handle.is_null() {
            return (0.0, false);
        }
        // The segmenter always passes exactly one hop. Keep the call safe for
        // direct users: pad a short frame and truncate a long one.
        let mut padded = [0_i16; HOP_SIZE];
        let frame = if frame.len() == HOP_SIZE {
            frame
        } else {
            let count = frame.len().min(HOP_SIZE);
            padded[..count].copy_from_slice(&frame[..count]);
            &padded[..]
        };

        let mut probability = 0.0_f32;
        let mut flag = 0_i32;
        // SAFETY: the handle is live, `frame` has HOP_SIZE samples, and both
        // out-pointers are valid for the duration of the call.
        let result = unsafe {
            (self.process)(
                self.handle,
                frame.as_ptr(),
                HOP_SIZE,
                &mut probability,
                &mut flag,
            )
        };
        if result != 0 {
            tracing::warn!(
                code = result,
                path = %self.path.display(),
                "ten_vad_process failed"
            );
            return (0.0, false);
        }
        (probability, flag != 0)
    }
}

fn native_file_name() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "libten_vad.so"
    }
    #[cfg(target_os = "macos")]
    {
        "libten_vad.dylib"
    }
    #[cfg(target_os = "windows")]
    {
        "ten_vad.dll"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        "libten_vad.so"
    }
}

fn default_candidates() -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from(native_file_name())];

    #[cfg(target_os = "linux")]
    {
        for python in ["python3.13", "python3.12", "python3.11", "python3.10"] {
            candidates.push(PathBuf::from(format!(
                "/opt/qsg/venv/lib/{python}/site-packages/ten_vad/lib/Linux/x64/libten_vad.so"
            )));
            candidates.push(PathBuf::from(format!(
                "/usr/local/lib/{python}/site-packages/ten_vad/lib/Linux/x64/libten_vad.so"
            )));
        }
        candidates.push(PathBuf::from("/opt/orbita/lib/libten_vad.so"));
        candidates.push(PathBuf::from("/usr/local/lib/libten_vad.so"));
        candidates.push(PathBuf::from("/usr/lib/libten_vad.so"));
    }

    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from(
            "/opt/qsg/venv/lib/python3.13/site-packages/ten_vad/lib/macOS/ten_vad.framework/Versions/A/ten_vad",
        ));
        candidates.push(PathBuf::from("/usr/local/lib/libten_vad.dylib"));
        candidates.push(PathBuf::from("/opt/homebrew/lib/libten_vad.dylib"));
    }

    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_missing_path_is_a_readable_error() {
        let error = match TenVadLibrary::load(Some("/nonexistent/libten_vad.so")) {
            Ok(_) => panic!("a missing explicit path must fail"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("TEN_VAD_LIB"), "{message}");
        assert!(message.contains("/nonexistent/libten_vad.so"), "{message}");
    }

    #[test]
    fn native_library_scores_frames_when_configured() {
        let explicit = std::env::var("TEN_VAD_LIB").ok();
        let library = match TenVadLibrary::load(explicit.as_deref()) {
            Ok(library) => library,
            Err(error) => {
                eprintln!("skipping TEN VAD FFI test: {error}");
                return;
            }
        };
        eprintln!(
            "loaded TEN VAD {} from {}",
            library.version().unwrap_or("?"),
            library.path().display()
        );
        let mut detector = library.create_detector(0.5).unwrap();
        for _ in 0..10 {
            let (probability, speech) = detector.process(&[0_i16; HOP_SIZE]);
            assert!(probability.is_finite());
            assert!(!speech, "silence must not be speech");
        }
    }
}
