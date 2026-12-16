//! The CUDA rung of the doc-side GEMM ladder (SEMANTIC_ENGINE.md §9 D1): cuBLAS SGEMM
//! with the encoder's weight matrices resident on the device.
//!
//! OPTIONAL BY CONSTRUCTION: nothing is linked at build time. The CUDA runtime and cuBLAS
//! are loaded with `dlopen` when the doc-side ladder is chosen; where they are absent (no
//! NVIDIA driver, no toolkit, macOS) the rung reports why and the ladder continues as
//! before. Search order: the directories in `VORPAL_CUDA_LIB_DIR` (path-list), then the
//! platform loader's own search (`LD_LIBRARY_PATH`, ld.so.cache, `PATH` on Windows) by
//! the libraries' sonames, CUDA 13 first, then 12.
//!
//! Numerics: plain fp32 SGEMM, math mode set to `CUBLAS_PEDANTIC_MATH` (no TF32, no
//! reduced-precision reductions), so the rung sits under the same parity bound as the
//! other doc-side rungs (cosine ≥ 0.9999 against `FixedOrder` on the goldens, tested in
//! tests/encoder.rs when a device is present). Like `Throughput` it is not bit-stable
//! across devices; the vector store files its rows under their own numeric family.
//!
//! Faults (allocation, copy, kernel errors) retire the rung with the stated reason; the
//! GEMM that faulted and every later one run on the next rung (`forward::gemm`).

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void};
use std::sync::Mutex;

type CudaError = c_int;
type CublasStatus = c_int;
type CublasHandle = *mut c_void;

const CUDA_MEMCPY_H2D: c_int = 1;
const CUDA_MEMCPY_D2H: c_int = 2;
const CUBLAS_OP_N: c_int = 0;
const CUBLAS_OP_T: c_int = 1;
const CUBLAS_PEDANTIC_MATH: c_int = 2;

struct Api {
  _cudart: libloading::Library,
  _cublas: libloading::Library,
  malloc: unsafe extern "C" fn(*mut *mut c_void, usize) -> CudaError,
  free: unsafe extern "C" fn(*mut c_void) -> CudaError,
  memcpy: unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int) -> CudaError,
  device_count: unsafe extern "C" fn(*mut c_int) -> CudaError,
  error_string: unsafe extern "C" fn(CudaError) -> *const c_char,
  create: unsafe extern "C" fn(*mut CublasHandle) -> CublasStatus,
  destroy: unsafe extern "C" fn(CublasHandle) -> CublasStatus,
  set_math_mode: unsafe extern "C" fn(CublasHandle, c_int) -> CublasStatus,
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
  ) -> CublasStatus,
}

fn candidates(stem_versions: &[&str]) -> Vec<std::path::PathBuf> {
  let mut out = Vec::new();
  let dirs: Vec<std::path::PathBuf> = std::env::var_os("VORPAL_CUDA_LIB_DIR")
    .map(|value| std::env::split_paths(&value).collect())
    .unwrap_or_default();
  for name in stem_versions {
    for dir in &dirs {
      out.push(dir.join(name));
    }
    out.push(std::path::PathBuf::from(name));
  }
  out
}

fn open_first(names: &[&str]) -> Result<libloading::Library, String> {
  let mut last = String::from("no candidate");
  for path in candidates(names) {
    // SAFETY: loading a shared library runs its initialisers; these are NVIDIA's CUDA
    // runtime / cuBLAS, loaded only on the doc-side ladder and never on the query path.
    match unsafe { libloading::Library::new(&path) } {
      Ok(lib) => return Ok(lib),
      Err(error) => last = format!("{}: {error}", path.display()),
    }
  }
  Err(last)
}

impl Api {
  fn load() -> Result<Api, String> {
    #[cfg(windows)]
    let (rt, bl): (&[&str], &[&str]) =
      (&["cudart64_13.dll", "cudart64_12.dll"], &["cublas64_13.dll", "cublas64_12.dll"]);
    #[cfg(not(windows))]
    let (rt, bl): (&[&str], &[&str]) =
      (&["libcudart.so.13", "libcudart.so.12", "libcudart.so"], &["libcublas.so.13", "libcublas.so.12", "libcublas.so"]);
    let cudart = open_first(rt).map_err(|e| format!("CUDA runtime not loadable ({e})"))?;
    let cublas = open_first(bl).map_err(|e| format!("cuBLAS not loadable ({e})"))?;
    macro_rules! sym {
      ($lib:expr, $name:literal) => {
        // SAFETY: the symbol types are the documented C signatures of CUDA 12/13.
        *unsafe { $lib.get($name) }.map_err(|e| format!("missing {}: {e}", String::from_utf8_lossy($name)))?
      };
    }
    Ok(Api {
      malloc: sym!(cudart, b"cudaMalloc\0"),
      free: sym!(cudart, b"cudaFree\0"),
      memcpy: sym!(cudart, b"cudaMemcpy\0"),
      device_count: sym!(cudart, b"cudaGetDeviceCount\0"),
      error_string: sym!(cudart, b"cudaGetErrorString\0"),
      create: sym!(cublas, b"cublasCreate_v2\0"),
      destroy: sym!(cublas, b"cublasDestroy_v2\0"),
      set_math_mode: sym!(cublas, b"cublasSetMathMode\0"),
      sgemm: sym!(cublas, b"cublasSgemm_v2\0"),
      _cudart: cudart,
      _cublas: cublas,
    })
  }

  fn check(&self, code: CudaError, what: &str) -> Result<(), String> {
    if code == 0 {
      return Ok(());
    }
    // SAFETY: cudaGetErrorString returns a static NUL-terminated string for any code.
    let text = unsafe { std::ffi::CStr::from_ptr((self.error_string)(code)) }.to_string_lossy().into_owned();
    Err(format!("cuda: {what} failed ({code}: {text})"))
  }
}

/// A device buffer of `len` f32 (freed on drop through the loaded API).
struct DeviceBuf {
  ptr: *mut c_void,
  len: usize,
}

struct Inner {
  handle: CublasHandle,
  /// Weight matrices keyed by their host slice `(address, len)` — the encoder's weights
  /// are memory-mapped for the handle's life, so the key is stable.
  resident: HashMap<(usize, usize), DeviceBuf>,
  x: Option<DeviceBuf>,
  out: Option<DeviceBuf>,
}

/// The CUDA GEMM rung. All device work is serialised behind one lock (the fill runs one
/// forward at a time; the GEMMs of a forward are sequential).
pub struct CudaGemm {
  api: Api,
  inner: Mutex<Inner>,
  fault: Mutex<Option<String>>,
  label: String,
}

impl std::fmt::Debug for CudaGemm {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("CudaGemm").field("label", &self.label).field("fault", &self.fault()).finish()
  }
}

// SAFETY: the raw device pointers and the cuBLAS handle are only touched under `inner`'s
// lock, and CUDA's runtime API is thread-safe for a single device.
unsafe impl Send for CudaGemm {}
unsafe impl Sync for CudaGemm {}

impl CudaGemm {
  /// Load the libraries, require a device, create the cuBLAS handle in pedantic fp32 mode.
  pub fn open() -> Result<CudaGemm, String> {
    if std::env::var_os("VORPAL_ENCODER_CUDA").is_some_and(|v| v == "off") {
      return Err("disabled by VORPAL_ENCODER_CUDA=off".to_string());
    }
    let api = Api::load()?;
    let mut count: c_int = 0;
    // SAFETY: plain out-parameter call.
    api.check(unsafe { (api.device_count)(&mut count) }, "cudaGetDeviceCount")?;
    if count < 1 {
      return Err("no CUDA device".to_string());
    }
    let mut handle: CublasHandle = std::ptr::null_mut();
    // SAFETY: out-parameter; the handle is destroyed in Drop.
    if unsafe { (api.create)(&mut handle) } != 0 {
      return Err("cublasCreate failed".to_string());
    }
    // SAFETY: valid handle.
    if unsafe { (api.set_math_mode)(handle, CUBLAS_PEDANTIC_MATH) } != 0 {
      // SAFETY: valid handle, destroyed once.
      unsafe { (api.destroy)(handle) };
      return Err("cublasSetMathMode(PEDANTIC) failed".to_string());
    }
    Ok(CudaGemm {
      api,
      inner: Mutex::new(Inner { handle, resident: HashMap::new(), x: None, out: None }),
      fault: Mutex::new(None),
      label: format!("cuda-cublas-sgemm ({count} device{})", if count == 1 { "" } else { "s" }),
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

  fn alloc(&self, len: usize) -> Result<DeviceBuf, String> {
    let mut ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: out-parameter allocation of `len` f32.
    self.api.check(unsafe { (self.api.malloc)(&mut ptr, len * 4) }, "cudaMalloc")?;
    Ok(DeviceBuf { ptr, len })
  }

  fn release(&self, buf: DeviceBuf) {
    // SAFETY: `buf.ptr` came from cudaMalloc and is freed once (ownership moved here).
    unsafe { (self.api.free)(buf.ptr) };
  }

  fn upload(&self, buf: &DeviceBuf, host: &[f32]) -> Result<(), String> {
    debug_assert!(host.len() <= buf.len);
    // SAFETY: `host.len()` f32 fit in `buf` (checked by every caller).
    self.api.check(
      unsafe { (self.api.memcpy)(buf.ptr, host.as_ptr().cast(), host.len() * 4, CUDA_MEMCPY_H2D) },
      "cudaMemcpy H2D",
    )
  }

  /// A scratch buffer of at least `len` f32 (grow-only).
  fn scratch(&self, slot: &mut Option<DeviceBuf>, len: usize) -> Result<*mut c_void, String> {
    if slot.as_ref().is_none_or(|buf| buf.len < len) {
      if let Some(old) = slot.take() {
        self.release(old);
      }
      *slot = Some(self.alloc(len)?);
    }
    Ok(slot.as_ref().map_or(std::ptr::null_mut(), |buf| buf.ptr))
  }

  /// `out[rows][rows_out] = x[rows][dim_in] · w[rows_out][dim_in]ᵀ` (row-major), as the
  /// column-major `outᵀ = w · xᵀ`: SGEMM(T, N, m = rows_out, n = rows, k = dim_in).
  pub fn gemm(&self, x: &[f32], dim_in: usize, w: &[f32], rows_out: usize, rows: usize, out: &mut [f32]) -> Result<(), String> {
    if let Some(fault) = self.fault() {
      return Err(fault);
    }
    let (m, n, k) = (
      c_int::try_from(rows_out).map_err(|_| "cuda: GEMM extent overflows c_int")?,
      c_int::try_from(rows).map_err(|_| "cuda: GEMM extent overflows c_int")?,
      c_int::try_from(dim_in).map_err(|_| "cuda: GEMM extent overflows c_int")?,
    );
    let mut inner = self.inner.lock().map_err(|_| "cuda: poisoned lock".to_string())?;
    let key = (w.as_ptr() as usize, w.len());
    let w_dev = match inner.resident.entry(key) {
      std::collections::hash_map::Entry::Occupied(entry) => entry.get().ptr,
      std::collections::hash_map::Entry::Vacant(entry) => {
        let buf = self.alloc(w.len())?;
        if let Err(error) = self.upload(&buf, w) {
          self.release(buf);
          return Err(error);
        }
        entry.insert(buf).ptr
      }
    };
    let Inner { handle, x: x_slot, out: out_slot, .. } = &mut *inner;
    let x_dev = self.scratch(x_slot, rows * dim_in)?;
    let out_dev = self.scratch(out_slot, rows * rows_out)?;
    // SAFETY: x_dev holds ≥ rows·dim_in f32.
    self.api.check(
      unsafe { (self.api.memcpy)(x_dev, x.as_ptr().cast(), rows * dim_in * 4, CUDA_MEMCPY_H2D) },
      "cudaMemcpy H2D",
    )?;
    let (alpha, beta) = (1.0f32, 0.0f32);
    // SAFETY: device operands sized as described above; leading dimensions per the
    // column-major mapping in this method's doc.
    let status = unsafe {
      (self.api.sgemm)(
        *handle,
        CUBLAS_OP_T,
        CUBLAS_OP_N,
        m,
        n,
        k,
        &alpha,
        w_dev.cast(),
        k,
        x_dev.cast(),
        k,
        &beta,
        out_dev.cast(),
        m,
      )
    };
    if status != 0 {
      return Err(format!("cublasSgemm failed (status {status})"));
    }
    // SAFETY: out holds rows·rows_out f32 (checked by forward::gemm); cudaMemcpy D2H
    // synchronises with the SGEMM on the default stream.
    self.api.check(
      unsafe { (self.api.memcpy)(out.as_mut_ptr().cast(), out_dev, rows * rows_out * 4, CUDA_MEMCPY_D2H) },
      "cudaMemcpy D2H",
    )
  }
}

impl Drop for CudaGemm {
  fn drop(&mut self) {
    if let Ok(mut guard) = self.inner.lock() {
      let inner = &mut *guard;
      let mut bufs: Vec<DeviceBuf> = inner.resident.drain().map(|(_, b)| b).collect();
      bufs.extend(inner.x.take());
      bufs.extend(inner.out.take());
      for buf in bufs {
        self.release(buf);
      }
      // SAFETY: the handle was created in `open` and is destroyed once.
      unsafe { (self.api.destroy)(inner.handle) };
    }
  }
}
