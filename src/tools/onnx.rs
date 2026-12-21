//! The ONNX Runtime environment every model session of the process is built on.
//!
//! Free of `crate::model`, routes and store imports, like `tools::embedding` and
//! `tools::tagging` that use it. Also whether a graph can run on the GPU.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use ort::{
    environment::Environment,
    session::{
        Session,
        builder::{GraphOptimizationLevel, SessionBuilder},
    },
    value::{Outlet, Tensor},
};

static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);

/// The process's ONNX Runtime environment, made on first use and kept for the life of
/// the process.
pub fn environment() -> ort::Result<Environment> {
    let mut environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(environment) = environment.as_ref() {
        return Ok(environment.clone());
    }
    let created = ort::init().with_name("redseat").build()?;
    *environment = Some(created.clone());
    Ok(created)
}

/// A session builder on the process's environment.
pub fn session_builder() -> ort::Result<SessionBuilder> {
    Session::builder(&environment()?)
}

/// The library the GPU provider of ONNX Runtime lives in, on Windows.
pub const GPU_LIBRARY: &str = "webgpu_dawn.dll";

/// Whether the ONNX Runtime of this build can run a graph on the GPU, and the
/// library it needs for that is there.
pub fn gpu_supported() -> bool {
    gpu_built_in() && gpu_library_present()
}

#[cfg(feature = "gpu")]
pub fn gpu_built_in() -> bool {
    use ort::ep::ExecutionProvider;
    ort::ep::WebGPU::is_available().unwrap_or(false)
}

/// The GPU provider is only compiled in the `gpu` build.
#[cfg(not(feature = "gpu"))]
pub fn gpu_built_in() -> bool {
    false
}

/// The server links the GPU library so that Windows loads it on first use, not at
/// startup (see `build.rs`): it starts without it. Using the GPU without it would
/// end the process, so the library is loaded here first, where failing is an answer.
#[cfg(windows)]
pub fn gpu_library_present() -> bool {
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut std::ffi::c_void;
    }
    let name: Vec<u16> = GPU_LIBRARY.encode_utf16().chain([0]).collect();
    // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call.
    !unsafe { LoadLibraryW(name.as_ptr()) }.is_null()
}

/// Elsewhere the library is loaded with the program, which would not run without it.
#[cfg(not(windows))]
pub fn gpu_library_present() -> bool {
    true
}

/// `builder` running its graph on the GPU (the WebGPU provider), failing instead of
/// quietly leaving the graph on the CPU. Check [`gpu_supported`] first: without its
/// library the GPU would end the process.
#[cfg(feature = "gpu")]
pub fn on_gpu(builder: SessionBuilder) -> Result<SessionBuilder, String> {
    use ort::ep::ExecutionProvider;
    builder
        .with_execution_providers([ort::ep::WebGPU::default().build().error_on_failure()])
        .map_err(|error| error.to_string())
}

/// The GPU provider is only compiled in the `gpu` build.
#[cfg(not(feature = "gpu"))]
pub fn on_gpu(_builder: SessionBuilder) -> Result<SessionBuilder, String> {
    Err("this build has no GPU provider".to_string())
}

/// The outputs of a run, read as `f32` and copied out of the session.
#[derive(Debug, Clone)]
pub struct OwnedOutput {
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

/// A model session on the GPU when it is asked for and works, else on the CPU. A run
/// that fails on the GPU (lost, out of memory) says nothing about its input: the session
/// moves to the CPU for good and the run is made again there.
pub struct DeviceSession {
    path: PathBuf,
    threads: usize,
    session: Session,
    on_gpu: bool,
    gpu_error: Option<String>,
}

impl DeviceSession {
    /// The model at `path`, on the GPU when `gpu` and the GPU can be used
    /// ([`gpu_supported`]) and loads it, else on the CPU with `threads` threads
    /// ([`DeviceSession::gpu_error`] says why the GPU was not used). Blocking.
    pub fn load(path: &Path, threads: usize, gpu: bool) -> ort::Result<Self> {
        let mut gpu_error = None;
        if gpu && gpu_supported() {
            match Self::session(path, threads, true) {
                Ok(session) => {
                    return Ok(Self {
                        path: path.to_path_buf(),
                        threads,
                        session,
                        on_gpu: true,
                        gpu_error: None,
                    });
                }
                Err(error) => gpu_error = Some(error),
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            threads,
            session: Self::session(path, threads, false).map_err(ort::Error::new)?,
            on_gpu: false,
            gpu_error,
        })
    }

    fn session(path: &Path, threads: usize, gpu: bool) -> Result<Session, String> {
        let text = |error: ort::Error<SessionBuilder>| error.to_string();
        let mut builder = session_builder()
            .map_err(|error| error.to_string())?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(text)?
            .with_intra_threads(threads)
            .map_err(text)?;
        if gpu {
            builder = on_gpu(builder)?;
        }
        builder
            .commit_from_file(path)
            .map_err(|error| error.to_string())
    }

    pub fn inputs(&self) -> &[Outlet] {
        self.session.inputs()
    }

    pub fn outputs(&self) -> &[Outlet] {
        self.session.outputs()
    }

    /// Whether the session runs on the GPU now.
    pub fn on_gpu(&self) -> bool {
        self.on_gpu
    }

    /// Why the GPU, asked for, was not used or stopped being used.
    pub fn gpu_error(&self) -> Option<&str> {
        self.gpu_error.as_deref()
    }

    /// The first `count` outputs of a run with `input` as the input `name`, in the model's
    /// order: only those are read as `f32`, so outputs of another type after them (a
    /// custom model's labels) are left alone.
    pub fn run_f32(
        &mut self,
        name: &str,
        input: &Tensor<f32>,
        count: usize,
    ) -> ort::Result<Vec<OwnedOutput>> {
        match Self::run_on(&mut self.session, name, input, count) {
            Err(error) if self.on_gpu => {
                self.gpu_error = Some(error.to_string());
                self.session =
                    Self::session(&self.path, self.threads, false).map_err(ort::Error::new)?;
                self.on_gpu = false;
                Self::run_on(&mut self.session, name, input, count)
            }
            result => result,
        }
    }

    fn run_on(
        session: &mut Session,
        name: &str,
        input: &Tensor<f32>,
        count: usize,
    ) -> ort::Result<Vec<OwnedOutput>> {
        let outputs = session.run(ort::inputs![name => input])?;
        outputs
            .values()
            .take(count)
            .map(|value| {
                let (shape, data) = value.try_extract_tensor::<f32>()?;
                Ok(OwnedOutput {
                    shape: shape.iter().map(|size| (*size).max(0) as usize).collect(),
                    data: data.to_vec(),
                })
            })
            .collect()
    }
}

/// CPU time the process has used so far, every thread counted (tests compare the CPU
/// cost of the GPU and the CPU).
#[cfg(all(test, windows))]
pub fn process_cpu_time() -> std::time::Duration {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the pseudo handle of the current process, and four FILETIMEs to fill.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    std::time::Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

#[cfg(all(test, not(windows)))]
pub fn process_cpu_time() -> std::time::Duration {
    std::time::Duration::ZERO
}
