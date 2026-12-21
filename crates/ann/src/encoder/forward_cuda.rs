//! The CUDA rung of the doc-side ladder (SEMANTIC_ENGINE.md §9 D1, §10 milestone 5): the
//! WHOLE forward pass on the device. Weights and the embedding table are resident; token
//! ids go in, CLS rows come out, nothing crosses the bus in between.
//!
//! OPTIONAL BY CONSTRUCTION: nothing is linked at build time. The driver (`libcuda`), the
//! CUDA runtime, cuBLAS and NVRTC are loaded with `dlopen` when the rung is opened; where
//! one is absent (no NVIDIA driver, no toolkit, macOS) the rung says which and the ladder
//! continues as before. Search order: the directories in `VORPAL_CUDA_LIB_DIR`
//! (path-list), then the platform loader's own search, CUDA 13 first, then 12.
//!
//! Shape of the work: the batch is ordered by length and cut into parts of at most
//! [`PART_TOKENS`] tokens. The six GEMMs and the norms run over a part's packed token rows
//! (no padding); attention runs as strided-batched SGEMMs over groups of similar length,
//! padded with zeros and masked in the softmax. cuBLAS does the matrix products, the seven
//! small kernels in `forward_cuda.cu` do the rest.
//!
//! Numerics: plain fp32 (`CUBLAS_PEDANTIC_MATH`, no TF32), under the same parity bound as
//! the other doc-side rungs (cosine ≥ 0.9999 against `FixedOrder`, tests/encoder.rs). Not
//! bit-stable across devices or batch shapes; the vector store files its rows under their
//! own numeric family.
//!
//! Faults (allocation, compile, launch) retire the rung with the stated reason; the batch
//! that faulted and every later one run on the next rung (`forward::forward_batch_with`).

use std::ffi::{CStr, CString, c_char, c_int, c_longlong, c_uint, c_void};
use std::sync::Mutex;

use super::forward::ModelWeights;

type CublasHandle = *mut c_void;

const CUDA_MEMCPY_H2D: c_int = 1;
const CUDA_MEMCPY_D2H: c_int = 2;
const CUBLAS_OP_N: c_int = 0;
const CUBLAS_OP_T: c_int = 1;
const CUBLAS_PEDANTIC_MATH: c_int = 2;

const KERNELS: &str = include_str!("forward_cuda.cu");

/// Tokens per part: enough to fill the device, small enough that the activations
/// (≈ 2 × inner + 6 × dim floats per token, about 0.55 GB for CodeRankEmbed) leave room on
/// a card that also drives a display.
const PART_TOKENS: usize = 12_288;
/// Attention score cells per group (f32 each): bounds the one quadratic buffer.
const GROUP_SCORES: usize = 48 << 20;
/// Longest sequence the rung takes; a batch holding a longer one runs on the next rung
/// (its scores alone would be gigabytes). Fills are capped far below this.
const LONGEST: usize = 1_024;

struct Api {
  malloc: unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int,
  free: unsafe extern "C" fn(*mut c_void) -> c_int,
  memcpy: unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int) -> c_int,
  device_count: unsafe extern "C" fn(*mut c_int) -> c_int,
  set_device: unsafe extern "C" fn(c_int) -> c_int,
  error_string: unsafe extern "C" fn(c_int) -> *const c_char,
  create: unsafe extern "C" fn(*mut CublasHandle) -> c_int,
  destroy: unsafe extern "C" fn(CublasHandle) -> c_int,
  set_math_mode: unsafe extern "C" fn(CublasHandle, c_int) -> c_int,
  #[allow(clippy::type_complexity)]
  sgemm: unsafe extern "C" fn(
    CublasHandle,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    *const f32,
    *const f32,
    c_int,
    *const f32,
    c_int,
    *const f32,
    *mut f32,
    c_int,
  ) -> c_int,
  #[allow(clippy::type_complexity)]
  sgemm_batched: unsafe extern "C" fn(
    CublasHandle,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    *const f32,
    *const f32,
    c_int,
    c_longlong,
    *const f32,
    c_int,
    c_longlong,
    *const f32,
    *mut f32,
    c_int,
    c_longlong,
    c_int,
  ) -> c_int,
  module_load: unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> c_int,
  module_unload: unsafe extern "C" fn(*mut c_void) -> c_int,
  module_function: unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *const c_char) -> c_int,
  #[allow(clippy::type_complexity)]
  launch: unsafe extern "C" fn(
    *mut c_void,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    *mut c_void,
    *mut *mut c_void,
    *mut *mut c_void,
  ) -> c_int,
  rtc_create: unsafe extern "C" fn(
    *mut *mut c_void,
    *const c_char,
    *const c_char,
    c_int,
    *const *const c_char,
    *const *const c_char,
  ) -> c_int,
  rtc_compile: unsafe extern "C" fn(*mut c_void, c_int, *const *const c_char) -> c_int,
  rtc_log_size: unsafe extern "C" fn(*mut c_void, *mut usize) -> c_int,
  rtc_log: unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int,
  rtc_ptx_size: unsafe extern "C" fn(*mut c_void, *mut usize) -> c_int,
  rtc_ptx: unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int,
  rtc_destroy: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
  /// Machine code for one architecture (NVRTC 11.1 and later): loads on any driver of the
  /// toolkit's major version, where PTX needs a driver at least as new as NVRTC.
  rtc_cubin_size: Option<unsafe extern "C" fn(*mut c_void, *mut usize) -> c_int>,
  rtc_cubin: Option<unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int>,
  device_attribute: unsafe extern "C" fn(*mut c_int, c_int, c_int) -> c_int,
  /// The libraries the pointers above live in.
  _libs: [libloading::Library; 4],
  _rtc_builtins: Option<libloading::Library>,
}

fn open_first(names: &[&str]) -> Result<libloading::Library, String> {
  let dirs: Vec<std::path::PathBuf> = std::env::var_os("VORPAL_CUDA_LIB_DIR")
    .map(|value| std::env::split_paths(&value).collect())
    .unwrap_or_default();
  let mut last = String::from("no candidate");
  for name in names {
    for path in dirs.iter().map(|dir| dir.join(name)).chain([std::path::PathBuf::from(name)]) {
      // SAFETY: loading a shared library runs its initialisers; these are NVIDIA's own
      // libraries, loaded only when the rung is opened.
      match unsafe { libloading::Library::new(&path) } {
        Ok(lib) => return Ok(lib),
        Err(error) => last = format!("{}: {error}", path.display()),
      }
    }
  }
  Err(last)
}

/// NVRTC opens its companion `nvrtc-builtins` library by bare name, which fails where the
/// toolkit's directory is not on the loader's path (NVIDIA's pip wheels). Loading it from
/// `VORPAL_CUDA_LIB_DIR` first makes that name resolve; without one, NVRTC finds its own
/// or says what is missing.
fn rtc_builtins() -> Option<libloading::Library> {
  let dirs = std::env::var_os("VORPAL_CUDA_LIB_DIR")?;
  let file = std::env::split_paths(&dirs)
    .filter_map(|dir| std::fs::read_dir(dir).ok())
    .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
    .find(|path| {
      let name = path.file_name().unwrap_or_default().to_string_lossy();
      name.starts_with("libnvrtc-builtins.so") || name.starts_with("nvrtc-builtins64_") && name.ends_with(".dll")
    })?;
  // SAFETY: NVIDIA's own library, as in `open_first`.
  unsafe { libloading::Library::new(file) }.ok()
}

impl Api {
  fn load() -> Result<Api, String> {
    #[cfg(windows)]
    let names: [(&str, &[&str]); 4] = [
      ("CUDA driver", &["nvcuda.dll"]),
      ("CUDA runtime", &["cudart64_13.dll", "cudart64_12.dll"]),
      ("cuBLAS", &["cublas64_13.dll", "cublas64_12.dll"]),
      ("NVRTC", &["nvrtc64_130_0.dll", "nvrtc64_120_0.dll"]),
    ];
    #[cfg(not(windows))]
    let names: [(&str, &[&str]); 4] = [
      ("CUDA driver", &["libcuda.so.1", "libcuda.so"]),
      ("CUDA runtime", &["libcudart.so.13", "libcudart.so.12", "libcudart.so"]),
      ("cuBLAS", &["libcublas.so.13", "libcublas.so.12", "libcublas.so"]),
      ("NVRTC", &["libnvrtc.so.13", "libnvrtc.so.12", "libnvrtc.so"]),
    ];
    let open = |(what, files): (&str, &[&str])| open_first(files).map_err(|e| format!("{what} not loadable ({e})"));
    let libs = [open(names[0])?, open(names[1])?, open(names[2])?, open(names[3])?];
    let [cuda, cudart, cublas, nvrtc] = &libs;
    macro_rules! sym {
      ($lib:expr, $name:literal) => {
        // SAFETY: the field types are the documented C signatures of CUDA 12/13.
        *unsafe { $lib.get($name) }.map_err(|e| format!("missing {}: {e}", String::from_utf8_lossy($name)))?
      };
    }
    Ok(Api {
      malloc: sym!(cudart, b"cudaMalloc\0"),
      free: sym!(cudart, b"cudaFree\0"),
      memcpy: sym!(cudart, b"cudaMemcpy\0"),
      device_count: sym!(cudart, b"cudaGetDeviceCount\0"),
      set_device: sym!(cudart, b"cudaSetDevice\0"),
      error_string: sym!(cudart, b"cudaGetErrorString\0"),
      create: sym!(cublas, b"cublasCreate_v2\0"),
      destroy: sym!(cublas, b"cublasDestroy_v2\0"),
      set_math_mode: sym!(cublas, b"cublasSetMathMode\0"),
      sgemm: sym!(cublas, b"cublasSgemm_v2\0"),
      sgemm_batched: sym!(cublas, b"cublasSgemmStridedBatched\0"),
      module_load: sym!(cuda, b"cuModuleLoadData\0"),
      module_unload: sym!(cuda, b"cuModuleUnload\0"),
      module_function: sym!(cuda, b"cuModuleGetFunction\0"),
      launch: sym!(cuda, b"cuLaunchKernel\0"),
      rtc_create: sym!(nvrtc, b"nvrtcCreateProgram\0"),
      rtc_compile: sym!(nvrtc, b"nvrtcCompileProgram\0"),
      rtc_log_size: sym!(nvrtc, b"nvrtcGetProgramLogSize\0"),
      rtc_log: sym!(nvrtc, b"nvrtcGetProgramLog\0"),
      rtc_ptx_size: sym!(nvrtc, b"nvrtcGetPTXSize\0"),
      rtc_ptx: sym!(nvrtc, b"nvrtcGetPTX\0"),
      rtc_destroy: sym!(nvrtc, b"nvrtcDestroyProgram\0"),
      // SAFETY: documented NVRTC signatures; absent before NVRTC 11.1.
      rtc_cubin_size: unsafe { nvrtc.get(b"nvrtcGetCUBINSize\0") }.ok().map(|f| *f),
      rtc_cubin: unsafe { nvrtc.get(b"nvrtcGetCUBIN\0") }.ok().map(|f| *f),
      device_attribute: sym!(cudart, b"cudaDeviceGetAttribute\0"),
      _libs: libs,
      _rtc_builtins: rtc_builtins(),
    })
  }

  fn check(&self, code: c_int, what: &str) -> Result<(), String> {
    if code == 0 {
      return Ok(());
    }
    // SAFETY: cudaGetErrorString returns a static NUL-terminated string for any code
    // (the driver API shares the runtime's code numbering).
    let text = unsafe { CStr::from_ptr((self.error_string)(code)) }.to_string_lossy().into_owned();
    Err(format!("cuda: {what} failed ({code}: {text})"))
  }

  /// The kernels as a module image for device 0: machine code for its architecture
  /// when NVRTC can make it, else PTX. An NVRTC newer than the driver makes PTX the
  /// driver refuses ("unsupported toolchain", as with a CUDA wheel newer than the
  /// installed driver); machine code from it still loads.
  fn module_image(&self) -> Result<Vec<u8>, String> {
    // cudaDevAttrComputeCapabilityMajor / Minor.
    let (mut major, mut minor): (c_int, c_int) = (0, 0);
    // SAFETY: plain out-parameter calls on device 0.
    let known = unsafe { (self.device_attribute)(&mut major, 75, 0) == 0 && (self.device_attribute)(&mut minor, 76, 0) == 0 };
    if known && major > 0 {
      if let Ok(cubin) = self.compile(Some(format!("--gpu-architecture=sm_{major}{minor}"))) {
        return Ok(cubin);
      }
    }
    self.compile(None)
  }

  /// Compile [`KERNELS`]: to machine code with an `--gpu-architecture=sm_XY` option,
  /// to PTX without one.
  fn compile(&self, arch: Option<String>) -> Result<Vec<u8>, String> {
    let cubin = match (&arch, self.rtc_cubin_size, self.rtc_cubin) {
      (None, ..) => None,
      (Some(_), Some(size), Some(get)) => Some((size, get)),
      (Some(_), ..) => return Err("cuda: NVRTC cannot emit machine code".to_string()),
    };
    let arch = arch.map(|a| CString::new(a).expect("no NUL"));
    let options: Vec<*const c_char> = arch.iter().map(|a| a.as_ptr()).collect();
    let source = CString::new(KERNELS).map_err(|e| format!("kernel source: {e}"))?;
    let mut program: *mut c_void = std::ptr::null_mut();
    // SAFETY: NUL-terminated source and name, no headers; the program is destroyed below.
    let created = unsafe {
      (self.rtc_create)(
        &mut program,
        source.as_ptr(),
        c"forward_cuda.cu".as_ptr(),
        0,
        std::ptr::null(),
        std::ptr::null(),
      )
    };
    if created != 0 {
      return Err(format!("cuda: nvrtcCreateProgram failed (status {created})"));
    }
    // SAFETY: valid program; every buffer is sized by the matching size query.
    let outcome = unsafe {
      let status = (self.rtc_compile)(program, options.len() as c_int, options.as_ptr());
      let mut size = 0usize;
      if status != 0 {
        (self.rtc_log_size)(program, &mut size);
        let mut log = vec![0u8; size.max(1)];
        (self.rtc_log)(program, log.as_mut_ptr().cast());
        Err(format!("cuda: kernel compile failed ({status}): {}", String::from_utf8_lossy(&log).trim_end_matches('\0')))
      } else if let Some((cubin_size, cubin)) = cubin {
        let sized = cubin_size(program, &mut size);
        let mut image = vec![0u8; size.max(1)];
        match sized.max(cubin(program, image.as_mut_ptr().cast())) {
          0 => Ok(image),
          code => Err(format!("cuda: nvrtcGetCUBIN failed (status {code})")),
        }
      } else {
        let sized = (self.rtc_ptx_size)(program, &mut size);
        let mut ptx = vec![0u8; size.max(1)];
        match sized.max((self.rtc_ptx)(program, ptx.as_mut_ptr().cast())) {
          0 => Ok(ptx),
          code => Err(format!("cuda: nvrtcGetPTX failed (status {code})")),
        }
      }
    };
    // SAFETY: destroyed once.
    unsafe { (self.rtc_destroy)(&mut program) };
    outcome
  }
}

/// A device buffer of `len` 4-byte elements, freed on drop.
struct DeviceBuf {
  ptr: *mut c_void,
  len: usize,
  free: unsafe extern "C" fn(*mut c_void) -> c_int,
}

impl DeviceBuf {
  fn f32(&self) -> *mut f32 {
    self.ptr.cast()
  }
}

impl Drop for DeviceBuf {
  fn drop(&mut self) {
    // SAFETY: `ptr` came from cudaMalloc and is freed once; the library it came from
    // outlives every buffer (`CudaEncoder` drops `api` last).
    unsafe { (self.free)(self.ptr) };
  }
}

struct DeviceLayer {
  wqkv: DeviceBuf,
  out_proj: DeviceBuf,
  norm1: (DeviceBuf, DeviceBuf),
  norm2: (DeviceBuf, DeviceBuf),
  fc11: DeviceBuf,
  fc12: DeviceBuf,
  fc2: DeviceBuf,
}

struct DeviceModel {
  words: DeviceBuf,
  token_type: DeviceBuf,
  norm: (DeviceBuf, DeviceBuf),
  layers: Vec<DeviceLayer>,
  cosine: DeviceBuf,
  sine: DeviceBuf,
  dim: usize,
  heads: usize,
  inner: usize,
  eps: f32,
  bytes: usize,
}

/// Grow-only work buffers, reused across batches.
#[derive(Default)]
struct Scratch {
  ids: Option<DeviceBuf>,
  starts: Option<DeviceBuf>,
  lengths: Option<DeviceBuf>,
  x: Option<DeviceBuf>,
  /// qkv rows, and later the MLP's value branch (the two are never live together).
  wide: Option<DeviceBuf>,
  gate: Option<DeviceBuf>,
  /// A dim-wide intermediate: attention context, then GEMM outputs before the residual.
  context: Option<DeviceBuf>,
  narrow: Option<DeviceBuf>,
  q: Option<DeviceBuf>,
  k: Option<DeviceBuf>,
  v: Option<DeviceBuf>,
  scores: Option<DeviceBuf>,
  cls: Option<DeviceBuf>,
}

/// The cuBLAS handle, destroyed on drop.
struct Blas {
  handle: CublasHandle,
  destroy: unsafe extern "C" fn(CublasHandle) -> c_int,
}

impl Drop for Blas {
  fn drop(&mut self) {
    // SAFETY: created in `CudaEncoder::open`, destroyed once.
    unsafe { (self.destroy)(self.handle) };
  }
}

struct Kernels {
  module: *mut c_void,
  unload: unsafe extern "C" fn(*mut c_void) -> c_int,
  embed: *mut c_void,
  add_norm: *mut c_void,
  split_heads: *mut c_void,
  softmax: *mut c_void,
  join_heads: *mut c_void,
  swiglu: *mut c_void,
  first_rows: *mut c_void,
}

impl Drop for Kernels {
  fn drop(&mut self) {
    // SAFETY: loaded in `CudaEncoder::open`, unloaded once.
    unsafe { (self.unload)(self.module) };
  }
}

/// Sequences whose attention runs as one padded batch: rows of the part's
/// `starts`/`lengths` tables.
#[derive(Debug, PartialEq)]
struct Group {
  first: usize,
  count: usize,
  longest: usize,
}

/// Cut length-sorted sequences into attention groups: a group ends where padding the next
/// sequence would waste more than a quarter of its width, or its scores would not fit.
fn attention_groups(lengths: &[u32], heads: usize) -> Vec<Group> {
  let mut groups: Vec<Group> = Vec::new();
  for (i, &length) in lengths.iter().enumerate() {
    let length = length as usize;
    if let Some(group) = groups.last_mut()
      && length * 4 <= (lengths[group.first] as usize + 4) * 5
      && (group.count + 1) * heads * length * length <= GROUP_SCORES
    {
      group.count += 1;
      group.longest = length;
      continue;
    }
    groups.push(Group { first: i, count: 1, longest: length });
  }
  groups
}

/// The CUDA rung: one model resident on one device. Work is serialised behind one lock.
pub struct CudaEncoder {
  // Field order is drop order: buffers first, `api` (the libraries) last.
  scratch: Mutex<Scratch>,
  model: DeviceModel,
  kernels: Kernels,
  blas: Blas,
  fault: Mutex<Option<String>>,
  label: String,
  api: Api,
}

impl std::fmt::Debug for CudaEncoder {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("CudaEncoder").field("label", &self.label).field("fault", &self.fault()).finish()
  }
}

// SAFETY: the device pointers and the cuBLAS handle are used only under `scratch`'s lock
// (or with exclusive access, in `open` and `drop`), each time after making the device's
// context current on the calling thread.
unsafe impl Send for CudaEncoder {}
unsafe impl Sync for CudaEncoder {}

/// Kernel arguments: each in an 8-byte slot, of which the kernel reads its own width.
fn at(buf: &DeviceBuf) -> u64 {
  buf.ptr as u64
}

fn extent(n: usize) -> Result<c_int, String> {
  c_int::try_from(n).map_err(|_| "cuda: extent overflows c_int".to_string())
}

impl CudaEncoder {
  /// Load the libraries, require a device, compile the kernels and make the model resident.
  pub(super) fn open(weights: &ModelWeights<'_>) -> Result<CudaEncoder, String> {
    if std::env::var_os("VORPAL_ENCODER_CUDA").is_some_and(|v| v == "off") {
      return Err("disabled by VORPAL_ENCODER_CUDA=off".to_string());
    }
    if weights.heads == 0 || !weights.dim.is_multiple_of(2 * weights.heads) {
      return Err("cuda: the head width must be even".to_string());
    }
    let api = Api::load()?;
    let mut count: c_int = 0;
    // SAFETY: plain out-parameter call.
    api.check(unsafe { (api.device_count)(&mut count) }, "cudaGetDeviceCount")?;
    if count < 1 {
      return Err("no CUDA device".to_string());
    }
    // SAFETY: device 0 exists; this initialises its context and makes it current here.
    api.check(unsafe { (api.set_device)(0) }, "cudaSetDevice")?;
    let mut handle: CublasHandle = std::ptr::null_mut();
    // SAFETY: out-parameter; `Blas` destroys the handle.
    if unsafe { (api.create)(&mut handle) } != 0 {
      return Err("cuda: cublasCreate failed".to_string());
    }
    let blas = Blas { handle, destroy: api.destroy };
    // SAFETY: valid handle.
    if unsafe { (api.set_math_mode)(blas.handle, CUBLAS_PEDANTIC_MATH) } != 0 {
      return Err("cuda: cublasSetMathMode(PEDANTIC) failed".to_string());
    }
    let image = api.module_image()?;
    let mut module: *mut c_void = std::ptr::null_mut();
    // SAFETY: a CUBIN image or NUL-terminated PTX; `Kernels` unloads the module.
    let mut loaded = unsafe { (api.module_load)(&mut module, image.as_ptr().cast()) };
    if loaded != 0 {
      // Machine code the driver refuses: fall back to PTX for the driver to compile.
      if let Ok(ptx) = api.compile(None) {
        // SAFETY: as above.
        loaded = unsafe { (api.module_load)(&mut module, ptx.as_ptr().cast()) };
      }
    }
    api.check(loaded, "cuModuleLoadData")?;
    let mut kernels = Kernels {
      module,
      unload: api.module_unload,
      embed: std::ptr::null_mut(),
      add_norm: std::ptr::null_mut(),
      split_heads: std::ptr::null_mut(),
      softmax: std::ptr::null_mut(),
      join_heads: std::ptr::null_mut(),
      swiglu: std::ptr::null_mut(),
      first_rows: std::ptr::null_mut(),
    };
    for (slot, name) in [
      (&mut kernels.embed, c"embed"),
      (&mut kernels.add_norm, c"add_norm"),
      (&mut kernels.split_heads, c"split_heads"),
      (&mut kernels.softmax, c"softmax"),
      (&mut kernels.join_heads, c"join_heads"),
      (&mut kernels.swiglu, c"swiglu"),
      (&mut kernels.first_rows, c"first_rows"),
    ] {
      // SAFETY: valid module, NUL-terminated name.
      api.check(unsafe { (api.module_function)(slot, module, name.as_ptr()) }, "cuModuleGetFunction")?;
    }
    let model = Self::upload_model(&api, weights)?;
    let label = format!("cuda-forward ({:.0} MB resident)", model.bytes as f64 / 1e6);
    Ok(CudaEncoder { scratch: Mutex::default(), model, kernels, blas, fault: Mutex::new(None), label, api })
  }

  fn upload_model(api: &Api, weights: &ModelWeights<'_>) -> Result<DeviceModel, String> {
    let bytes = std::cell::Cell::new(0usize);
    let resident = |host: &[f32]| -> Result<DeviceBuf, String> {
      let buf = alloc(api, host.len())?;
      upload(api, &buf, host)?;
      bytes.set(bytes.get() + host.len() * 4);
      Ok(buf)
    };
    let half = weights.dim / weights.heads / 2;
    let angle = |position: usize, f: usize| {
      position as f64 / weights.rotary_base.powf(f as f64 / half as f64)
    };
    let table = |of: fn(f64) -> f64| -> Vec<f32> {
      (0..LONGEST).flat_map(|p| (0..half).map(move |f| of(angle(p, f)) as f32)).collect()
    };
    let layers = weights
      .layers
      .iter()
      .map(|layer| {
        Ok(DeviceLayer {
          wqkv: resident(layer.wqkv)?,
          out_proj: resident(layer.out_proj)?,
          norm1: (resident(layer.norm1_weight)?, resident(layer.norm1_bias)?),
          norm2: (resident(layer.norm2_weight)?, resident(layer.norm2_bias)?),
          fc11: resident(layer.fc11)?,
          fc12: resident(layer.fc12)?,
          fc2: resident(layer.fc2)?,
        })
      })
      .collect::<Result<Vec<_>, String>>()?;
    Ok(DeviceModel {
      words: resident(weights.word_embeddings)?,
      token_type: resident(weights.token_type_row0)?,
      norm: (resident(weights.emb_ln_weight)?, resident(weights.emb_ln_bias)?),
      layers,
      cosine: resident(&table(f64::cos))?,
      sine: resident(&table(f64::sin))?,
      dim: weights.dim,
      heads: weights.heads,
      inner: weights.inner,
      eps: weights.layer_norm_eps as f32,
      bytes: bytes.get(),
    })
  }

  pub fn label(&self) -> &str {
    &self.label
  }

  pub fn fault(&self) -> Option<String> {
    self.fault.lock().ok().and_then(|slot| slot.clone())
  }

  pub fn retire(&self, reason: String) {
    if let Ok(mut slot) = self.fault.lock()
      && slot.is_none()
    {
      *slot = Some(reason);
    }
  }

  /// Whether this rung takes a batch whose longest sequence has `longest` tokens.
  pub(super) fn takes(&self, longest: usize) -> bool {
    longest <= LONGEST && self.fault().is_none()
  }

  /// CLS rows (pre-normalization) of `sequences`, in their order. The caller has checked
  /// that every sequence is non-empty, within [`Self::takes`], and inside the vocabulary.
  pub(super) fn forward(&self, sequences: &[&[u32]]) -> Result<Vec<Vec<f32>>, String> {
    let mut scratch = self.scratch.lock().map_err(|_| "cuda: poisoned lock".to_string())?;
    // SAFETY: device 0 was opened in `open`; makes its context current on this thread.
    self.api.check(unsafe { (self.api.set_device)(0) }, "cudaSetDevice")?;
    let mut order: Vec<usize> = (0..sequences.len()).collect();
    order.sort_by_key(|&i| sequences[i].len());
    let mut rows = vec![Vec::new(); sequences.len()];
    let mut rest = order.as_slice();
    while !rest.is_empty() {
      let mut tokens = 0usize;
      let fits = rest
        .iter()
        .take_while(|&&i| {
          tokens += sequences[i].len();
          tokens <= PART_TOKENS
        })
        .count()
        .max(1);
      let (part, later) = rest.split_at(fits);
      let batch: Vec<&[u32]> = part.iter().map(|&i| sequences[i]).collect();
      // One part per device turn (crate::gpu): a long document batch lets searches in
      // between its parts.
      let cls = {
        let _turn = crate::gpu::turn();
        self.part(&mut scratch, &batch)?
      };
      for (&i, row) in part.iter().zip(cls.chunks_exact(self.model.dim)) {
        rows[i] = row.to_vec();
      }
      rest = later;
    }
    Ok(rows)
  }

  /// One part (length-sorted sequences) through the whole model: `[sequences][dim]`.
  fn part(&self, scratch: &mut Scratch, sequences: &[&[u32]]) -> Result<Vec<f32>, String> {
    let m = &self.model;
    let (dim, heads, inner) = (m.dim, m.heads, m.inner);
    let head_dim = dim / heads;
    let ids = sequences.concat();
    let total = ids.len();
    let lengths: Vec<u32> = sequences.iter().map(|ids| ids.len() as u32).collect();
    let starts: Vec<u32> = lengths.iter().scan(0u32, |at, &n| Some(std::mem::replace(at, *at + n))).collect();
    let groups = attention_groups(&lengths, heads);
    let padded = groups.iter().map(|g| g.count * g.longest * dim).max().unwrap_or(0);
    let cells = groups.iter().map(|g| g.count * heads * g.longest * g.longest).max().unwrap_or(0);

    let api = &self.api;
    let ids_dev = grown(api, &mut scratch.ids, total)?;
    let starts_dev = grown(api, &mut scratch.starts, starts.len())?;
    let lengths_dev = grown(api, &mut scratch.lengths, lengths.len())?;
    let x = grown(api, &mut scratch.x, total * dim)?;
    let wide = grown(api, &mut scratch.wide, total * inner.max(3 * dim))?;
    let gate = grown(api, &mut scratch.gate, total * inner)?;
    let context = grown(api, &mut scratch.context, total * dim)?;
    let narrow = grown(api, &mut scratch.narrow, total * dim)?;
    let q = grown(api, &mut scratch.q, padded)?;
    let k = grown(api, &mut scratch.k, padded)?;
    let v = grown(api, &mut scratch.v, padded)?;
    let scores = grown(api, &mut scratch.scores, cells)?;
    let cls = grown(api, &mut scratch.cls, sequences.len() * dim)?;
    upload(api, ids_dev, &ids)?;
    upload(api, starts_dev, &starts)?;
    upload(api, lengths_dev, &lengths)?;

    let norm = |add: Option<&DeviceBuf>, (w, b): &(DeviceBuf, DeviceBuf)| {
      let args = [at(x), add.map_or(0, at), at(w), at(b), u64::from(m.eps.to_bits()), dim as u64];
      self.launch(self.kernels.add_norm, "add_norm", total, 128, &args)
    };
    let each = |kernel, what, args: &[u64], n: usize| self.launch(kernel, what, n.div_ceil(256), 256, args);

    let n = total * dim;
    let args = [at(x), at(&m.words), at(&m.token_type), at(ids_dev), dim as u64, n as u64];
    each(self.kernels.embed, "embed", &args, n)?;
    norm(None, &m.norm)?;
    for layer in &m.layers {
      self.project(x, dim, &layer.wqkv, 3 * dim, total, wide)?;
      for group in &groups {
        let (longest, batches) = (group.longest, group.count * heads);
        // The group's rows of the two tables (u32 elements).
        let first = group.first as u64 * 4;
        let (starts, lengths) = (at(starts_dev) + first, at(lengths_dev) + first);
        let n = group.count * longest * dim;
        let shape = [longest as u64, heads as u64, head_dim as u64, n as u64];
        let mut args = vec![at(wide), starts, lengths, at(&m.cosine), at(&m.sine), at(q), at(k), at(v)];
        args.extend(shape);
        each(self.kernels.split_heads, "split_heads", &args, n)?;
        let scale = 1.0 / (head_dim as f32).sqrt();
        // Row-major scores[i][j] = q_i · k_j, i.e. column-major kᵀ·q.
        self.batched(CUBLAS_OP_T, [longest, longest, head_dim], scale, (k, head_dim), (q, head_dim), (scores, longest), batches)?;
        let args = [at(scores), lengths, longest as u64, heads as u64];
        self.launch(self.kernels.softmax, "softmax", batches * longest, 32, &args)?;
        // Row-major out[i] = Σ_j weights[i][j] · v_j, i.e. column-major v·weights. `q` is
        // spent, so it holds the result.
        self.batched(CUBLAS_OP_N, [head_dim, longest, longest], 1.0, (v, head_dim), (scores, longest), (q, head_dim), batches)?;
        let mut args = vec![at(q), starts, lengths, at(context)];
        args.extend(shape);
        each(self.kernels.join_heads, "join_heads", &args, n)?;
      }
      self.project(context, dim, &layer.out_proj, dim, total, narrow)?;
      norm(Some(narrow), &layer.norm1)?;
      self.project(x, dim, &layer.fc11, inner, total, wide)?;
      self.project(x, dim, &layer.fc12, inner, total, gate)?;
      let n = total * inner;
      each(self.kernels.swiglu, "swiglu", &[at(wide), at(gate), n as u64], n)?;
      self.project(wide, inner, &layer.fc2, dim, total, narrow)?;
      norm(Some(narrow), &layer.norm2)?;
    }
    let n = sequences.len() * dim;
    each(self.kernels.first_rows, "first_rows", &[at(x), at(starts_dev), at(cls), dim as u64, n as u64], n)?;
    let mut out = vec![0.0f32; n];
    // SAFETY: `cls` and `out` hold n f32; the copy waits for the default stream's work.
    let code = unsafe { (api.memcpy)(out.as_mut_ptr().cast(), cls.ptr, n * 4, CUDA_MEMCPY_D2H) };
    api.check(code, "cudaMemcpy D2H")?;
    if out.iter().any(|value| !value.is_finite()) {
      return Err("cuda: the forward produced a non-finite embedding".to_string());
    }
    Ok(out)
  }

  /// `out[rows][rows_out] = x[rows][dim_in] · w[rows_out][dim_in]ᵀ` (row-major), as the
  /// column-major `outᵀ = w · xᵀ`.
  fn project(&self, x: &DeviceBuf, dim_in: usize, w: &DeviceBuf, rows_out: usize, rows: usize, out: &DeviceBuf) -> Result<(), String> {
    if x.len < rows * dim_in || w.len < rows_out * dim_in || out.len < rows * rows_out {
      return Err("cuda: GEMM operand shapes disagree (invariant)".to_string());
    }
    let (m, n, k) = (extent(rows_out)?, extent(rows)?, extent(dim_in)?);
    let (alpha, beta) = (1.0f32, 0.0f32);
    // SAFETY: operand sizes checked above, leading dimensions per the mapping above.
    let status = unsafe {
      (self.api.sgemm)(
        self.blas.handle,
        CUBLAS_OP_T,
        CUBLAS_OP_N,
        m,
        n,
        k,
        &alpha,
        w.f32(),
        k,
        x.f32(),
        k,
        &beta,
        out.f32(),
        m,
      )
    };
    if status == 0 { Ok(()) } else { Err(format!("cuda: cublasSgemm failed (status {status})")) }
  }

  /// `batches` column-major products `c = alpha · op(a) · b` of extents `[m, n, k]`, the
  /// operands (with their leading dimensions) stored back to back.
  #[allow(clippy::too_many_arguments)]
  fn batched(
    &self,
    op_a: c_int,
    [m, n, k]: [usize; 3],
    alpha: f32,
    (a, lda): (&DeviceBuf, usize),
    (b, ldb): (&DeviceBuf, usize),
    (c, ldc): (&DeviceBuf, usize),
    batches: usize,
  ) -> Result<(), String> {
    let strides = [lda * if op_a == CUBLAS_OP_N { k } else { m }, ldb * n, ldc * n];
    if a.len < strides[0] * batches || b.len < strides[1] * batches || c.len < strides[2] * batches {
      return Err("cuda: batched GEMM operand shapes disagree (invariant)".to_string());
    }
    let beta = 0.0f32;
    // SAFETY: operand sizes checked above.
    let status = unsafe {
      (self.api.sgemm_batched)(
        self.blas.handle,
        op_a,
        CUBLAS_OP_N,
        extent(m)?,
        extent(n)?,
        extent(k)?,
        &alpha,
        a.f32(),
        extent(lda)?,
        strides[0] as c_longlong,
        b.f32(),
        extent(ldb)?,
        strides[1] as c_longlong,
        &beta,
        c.f32(),
        extent(ldc)?,
        strides[2] as c_longlong,
        extent(batches)?,
      )
    };
    if status == 0 { Ok(()) } else { Err(format!("cuda: cublasSgemmStridedBatched failed (status {status})")) }
  }

  fn launch(&self, kernel: *mut c_void, what: &str, blocks: usize, threads: c_uint, args: &[u64]) -> Result<(), String> {
    let blocks = c_uint::try_from(blocks).map_err(|_| "cuda: launch extent overflows".to_string())?;
    let mut slots: Vec<*mut c_void> = args.iter().map(|arg| std::ptr::from_ref(arg).cast_mut().cast()).collect();
    // SAFETY: `slots` points at one 8-byte slot per kernel parameter, in declaration order
    // (little-endian, so a 4-byte parameter reads its value); the driver copies them
    // before returning.
    let code = unsafe {
      (self.api.launch)(
        kernel,
        blocks,
        1,
        1,
        threads,
        1,
        1,
        0,
        std::ptr::null_mut(),
        slots.as_mut_ptr(),
        std::ptr::null_mut(),
      )
    };
    self.api.check(code, what)
  }
}

impl Drop for CudaEncoder {
  fn drop(&mut self) {
    // SAFETY: makes the context current for the field drops that follow.
    unsafe { (self.api.set_device)(0) };
  }
}

/// A device buffer of `len` 4-byte elements.
fn alloc(api: &Api, len: usize) -> Result<DeviceBuf, String> {
  let mut ptr: *mut c_void = std::ptr::null_mut();
  // SAFETY: out-parameter allocation.
  api.check(unsafe { (api.malloc)(&mut ptr, len * 4) }, "cudaMalloc")?;
  Ok(DeviceBuf { ptr, len, free: api.free })
}

/// Copy `host` (4-byte elements) to the start of `buf`.
fn upload<T: Copy>(api: &Api, buf: &DeviceBuf, host: &[T]) -> Result<(), String> {
  if size_of::<T>() != 4 || host.len() > buf.len {
    return Err("cuda: upload does not fit its buffer (invariant)".to_string());
  }
  // SAFETY: both sides hold host.len() 4-byte elements.
  api.check(unsafe { (api.memcpy)(buf.ptr, host.as_ptr().cast(), host.len() * 4, CUDA_MEMCPY_H2D) }, "cudaMemcpy H2D")
}

/// The work buffer in `slot`, reallocated when it holds fewer than `len` elements.
fn grown<'a>(api: &Api, slot: &'a mut Option<DeviceBuf>, len: usize) -> Result<&'a DeviceBuf, String> {
  if slot.as_ref().is_none_or(|buf| buf.len < len) {
    // Free first: the old buffer's memory may be what the new one needs.
    *slot = None;
    *slot = Some(alloc(api, len)?);
  }
  slot.as_ref().ok_or_else(|| "cuda: no work buffer (invariant)".to_string())
}

#[cfg(test)]
mod tests {
  use super::{GROUP_SCORES, Group, attention_groups};

  #[test]
  fn attention_groups_cover_every_sequence_once_and_bound_padding_and_scores() {
    let heads = 12;
    let mut lengths: Vec<u32> = (0..600).map(|i| 3 + (i * 37) % 395).collect();
    lengths.extend([1024; 9]);
    lengths.sort_unstable();
    let groups = attention_groups(&lengths, heads);
    let mut next = 0;
    for Group { first, count, longest } in &groups {
      assert_eq!(*first, next, "groups are contiguous");
      next += count;
      let members = &lengths[*first..first + count];
      assert_eq!(members.iter().max().copied(), Some(*longest as u32));
      assert!(*count == 1 || longest * 4 <= (members[0] as usize + 4) * 5, "padding bound");
      assert!(*count == 1 || count * heads * longest * longest <= GROUP_SCORES, "score bound");
    }
    assert_eq!(next, lengths.len());
    assert!(attention_groups(&[], heads).is_empty());
  }
}
