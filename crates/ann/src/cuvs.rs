//! Exact vector search on an NVIDIA GPU through cuVS (brute force), loaded at run time.
//!
//! Opt-in: nothing here runs unless the caller asks for it (`VORPAL_VECTOR_BACKEND`, read
//! by the index crate). The default build has no CUDA dependency: `libcuvs_c` and the
//! libraries it needs are opened with `dlopen` the first time a device matrix is made.
//! Search order: the directories in `VORPAL_CUVS_LIB_DIR` (`:`-separated; for a pip
//! install, the `lib64` folders of `libcuvs`, `librmm`, `libkvikio` and `rapids_logger`
//! in the environment's `site-packages`), then the system's loader path. cuVS reaches
//! CUDA, cuBLAS and the rest through its own run path.
//!
//! The device holds a matrix's rows as f16, as the CPU rescore reads them; a search sends
//! one f16 query and, when not every row is admitted, a bitmap of the admitted rows, and
//! gets back the `k` rows with the largest inner product. The caller rescores those on
//! the host with the same fixed-order law as the CPU path, so scores and their order are
//! the CPU's bit for bit; only which rows reach the rescore differs: all of the true top
//! `k` here, an int8 approximation of it there.

use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::encoder::f32_to_f16_bits;

// ---------------------------------------------------------------- DLPack (v1.0 layout)

#[repr(C)]
#[derive(Clone, Copy)]
struct DlDevice {
  device_type: i32,
  device_id: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DlDataType {
  code: u8,
  bits: u8,
  lanes: u16,
}

#[repr(C)]
struct DlTensor {
  data: *mut c_void,
  device: DlDevice,
  ndim: i32,
  dtype: DlDataType,
  shape: *mut i64,
  strides: *mut i64,
  byte_offset: u64,
}

#[repr(C)]
struct DlManagedTensor {
  dl_tensor: DlTensor,
  manager_ctx: *mut c_void,
  deleter: Option<unsafe extern "C" fn(*mut DlManagedTensor)>,
}

const DL_CPU: i32 = 1;
const DL_CUDA: i32 = 2;
const DL_INT: u8 = 0;
const DL_UINT: u8 = 1;
const DL_FLOAT: u8 = 2;

/// A tensor descriptor over memory owned elsewhere; `shape` must outlive it.
fn tensor(data: *mut c_void, device_type: i32, code: u8, bits: u8, shape: &mut [i64]) -> DlManagedTensor {
  DlManagedTensor {
    dl_tensor: DlTensor {
      data,
      device: DlDevice { device_type, device_id: 0 },
      ndim: shape.len() as i32,
      dtype: DlDataType { code, bits, lanes: 1 },
      shape: shape.as_mut_ptr(),
      strides: std::ptr::null_mut(),
      byte_offset: 0,
    },
    manager_ctx: std::ptr::null_mut(),
    deleter: None,
  }
}

// ---------------------------------------------------------------- the library

const SUCCESS: i32 = 1;
const INNER_PRODUCT: i32 = 6;
const NO_FILTER: i32 = 0;
const BITMAP: i32 = 2;

#[repr(C)]
struct Filter {
  addr: usize,
  kind: i32,
}

type Res = usize;
type Index = *mut c_void;

struct Api {
  resources_create: unsafe extern "C" fn(*mut Res) -> i32,
  resources_destroy: unsafe extern "C" fn(Res) -> i32,
  stream_sync: unsafe extern "C" fn(Res) -> i32,
  workspace_pool: Option<unsafe extern "C" fn(Res, usize) -> i32>,
  stream_set: unsafe extern "C" fn(Res, *mut c_void) -> i32,
  /// `cuStreamCreate` / `cuStreamDestroy` from the CUDA driver (cuVS carries its own
  /// runtime, so the driver is the one library every caller shares).
  stream_create: unsafe extern "C" fn(*mut *mut c_void, u32) -> i32,
  stream_destroy: unsafe extern "C" fn(*mut c_void) -> i32,
  cu_init: unsafe extern "C" fn(u32) -> i32,
  primary_retain: unsafe extern "C" fn(*mut *mut c_void, i32) -> i32,
  ctx_push: unsafe extern "C" fn(*mut c_void) -> i32,
  ctx_pop: unsafe extern "C" fn(*mut *mut c_void) -> i32,
  last_error: unsafe extern "C" fn() -> *const c_char,
  alloc: unsafe extern "C" fn(Res, *mut *mut c_void, usize) -> i32,
  free: unsafe extern "C" fn(Res, *mut c_void, usize) -> i32,
  copy: unsafe extern "C" fn(Res, *mut DlManagedTensor, *mut DlManagedTensor) -> i32,
  index_create: unsafe extern "C" fn(*mut Index) -> i32,
  index_destroy: unsafe extern "C" fn(Index) -> i32,
  build: unsafe extern "C" fn(Res, *mut DlManagedTensor, i32, f32, Index) -> i32,
  search: unsafe extern "C" fn(Res, Index, *mut DlManagedTensor, *mut DlManagedTensor, *mut DlManagedTensor, Filter) -> i32,
  _libs: Vec<libloading::Library>,
}

// The function pointers are plain C entry points; the libraries stay loaded for the process.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// Libraries `libcuvs` needs before it can load, in order; each is opened from the
/// configured directories when found there, and left to the loader otherwise.
const PRELOAD: [&str; 4] = ["librapids_logger.so", "librmm.so", "libkvikio.so", "libcuvs.so"];

fn dirs() -> Vec<PathBuf> {
  std::env::var_os("VORPAL_CUVS_LIB_DIR")
    .map(|v| std::env::split_paths(&v).collect())
    .unwrap_or_default()
}

fn open(name: &str, dirs: &[PathBuf], required: bool) -> Result<Option<libloading::Library>, String> {
  for dir in dirs {
    let path = dir.join(name);
    if path.is_file() {
      return unsafe { libloading::Library::new(&path) }
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()));
    }
  }
  match unsafe { libloading::Library::new(name) } {
    Ok(lib) => Ok(Some(lib)),
    Err(e) if required => Err(format!("{name}: {e}")),
    Err(_) => Ok(None),
  }
}

fn load() -> Result<Api, String> {
  let dirs = dirs();
  let mut libs = Vec::new();
  for name in PRELOAD {
    if let Some(lib) = open(name, &dirs, name == "libcuvs.so")? {
      libs.push(lib);
    }
  }
  let c = open("libcuvs_c.so", &dirs, true)?.expect("required");
  let driver = open("libcuda.so.1", &[], true)?.expect("required");
  macro_rules! sym {
    ($name:literal) => {
      *unsafe { c.get($name) }.map_err(|e| format!("{}: {e}", String::from_utf8_lossy($name)))?
    };
  }
  let api = Api {
    resources_create: sym!(b"cuvsResourcesCreate"),
    resources_destroy: sym!(b"cuvsResourcesDestroy"),
    stream_sync: sym!(b"cuvsStreamSync"),
    // Newer than cuVS 25.x; without it the workspace comes from the device resource.
    workspace_pool: unsafe { c.get(b"cuvsResourcesSetWorkspacePool") }.ok().map(|f| *f),
    stream_set: sym!(b"cuvsStreamSet"),
    stream_create: *unsafe { driver.get(b"cuStreamCreate") }.map_err(|e| format!("cuStreamCreate: {e}"))?,
    stream_destroy: *unsafe { driver.get(b"cuStreamDestroy_v2") }.map_err(|e| format!("cuStreamDestroy: {e}"))?,
    cu_init: *unsafe { driver.get(b"cuInit") }.map_err(|e| format!("cuInit: {e}"))?,
    primary_retain: *unsafe { driver.get(b"cuDevicePrimaryCtxRetain") }.map_err(|e| format!("cuDevicePrimaryCtxRetain: {e}"))?,
    ctx_push: *unsafe { driver.get(b"cuCtxPushCurrent_v2") }.map_err(|e| format!("cuCtxPushCurrent: {e}"))?,
    ctx_pop: *unsafe { driver.get(b"cuCtxPopCurrent_v2") }.map_err(|e| format!("cuCtxPopCurrent: {e}"))?,
    last_error: sym!(b"cuvsGetLastErrorText"),
    alloc: sym!(b"cuvsRMMAlloc"),
    free: sym!(b"cuvsRMMFree"),
    copy: sym!(b"cuvsMatrixCopy"),
    index_create: sym!(b"cuvsBruteForceIndexCreate"),
    index_destroy: sym!(b"cuvsBruteForceIndexDestroy"),
    build: sym!(b"cuvsBruteForceBuild"),
    search: sym!(b"cuvsBruteForceSearch"),
    _libs: {
      libs.push(c);
      libs.push(driver);
      libs
    },
  };
  Ok(api)
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api() -> Result<&'static Api, String> {
  API.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// Whether cuVS loads in this process (loads it on the first call).
pub fn available() -> Result<(), String> {
  api().map(|_| ())
}

impl Api {
  fn check(&self, status: i32, what: &str) -> Result<(), String> {
    if status == SUCCESS {
      return Ok(());
    }
    let text = unsafe { (self.last_error)() };
    let text = if text.is_null() {
      String::from("(no error text)")
    } else {
      unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
    };
    Err(format!("cuVS {what}: {text}"))
  }
}

// ---------------------------------------------------------------- device memory

/// One device allocation, freed through the resources that made it.
struct DeviceBuf {
  ptr: *mut c_void,
  bytes: usize,
}

/// The first reservation of a matrix's workspace pool; it grows when a batch needs more.
const WORKSPACE_BYTES: usize = 64 << 20;

struct Device {
  api: &'static Api,
  res: Res,
  stream: *mut c_void,
}

/// `CU_STREAM_NON_BLOCKING`: no implicit wait on the legacy default stream, where other
/// GPU users in the process (the CUDA encoder's copies) run.
const STREAM_NON_BLOCKING: u32 = 1;

impl Device {
  fn new() -> Result<Device, String> {
    let api = api()?;
    let mut res: Res = 0;
    api.check(unsafe { (api.resources_create)(&mut res) }, "resources")?;
    let mut stream = std::ptr::null_mut();
    // In device 0's primary context, the one the CUDA runtime (cuVS's and the encoder's)
    // works in; the retain is held for the process, as the runtime holds it.
    let made = unsafe {
      let mut ctx = std::ptr::null_mut();
      let mut popped = std::ptr::null_mut();
      (api.cu_init)(0) == 0
        && (api.primary_retain)(&mut ctx, 0) == 0
        && (api.ctx_push)(ctx) == 0
        && {
          let created = (api.stream_create)(&mut stream, STREAM_NON_BLOCKING) == 0;
          (api.ctx_pop)(&mut popped);
          created
        }
    };
    if !made {
      unsafe { (api.resources_destroy)(res) };
      return Err(String::from("cuVS: cuStreamCreate failed"));
    }
    let device = Device { api, res, stream };
    api.check(unsafe { (api.stream_set)(res, stream) }, "stream")?;
    // A search's temporary buffers from a pool: with the plain device resource every
    // search ends in a cudaFree, which waits for the whole device, the encoder's work too.
    if let Some(pool) = api.workspace_pool {
      api.check(unsafe { pool(res, WORKSPACE_BYTES) }, "workspace pool")?;
    }
    Ok(device)
  }

  fn alloc(&self, bytes: usize) -> Result<DeviceBuf, String> {
    let mut ptr = std::ptr::null_mut();
    self.api.check(unsafe { (self.api.alloc)(self.res, &mut ptr, bytes.max(1)) }, "alloc")?;
    Ok(DeviceBuf { ptr, bytes: bytes.max(1) })
  }

  fn release(&self, buf: &DeviceBuf) {
    unsafe { (self.api.free)(self.res, buf.ptr, buf.bytes) };
  }

  /// Copy a host matrix of `shape` into `dst` (same shape, on the device), or back.
  fn copy(&self, src: (*mut c_void, i32), dst: (*mut c_void, i32), kind: (u8, u8), shape: &[i64]) -> Result<(), String> {
    let (mut a, mut b) = (shape.to_vec(), shape.to_vec());
    let mut from = tensor(src.0, src.1, kind.0, kind.1, &mut a);
    let mut to = tensor(dst.0, dst.1, kind.0, kind.1, &mut b);
    self.api.check(unsafe { (self.api.copy)(self.res, &mut from, &mut to) }, "copy")
  }

  fn sync(&self) -> Result<(), String> {
    self.api.check(unsafe { (self.api.stream_sync)(self.res) }, "sync")
  }
}

impl Drop for Device {
  fn drop(&mut self) {
    unsafe { (self.api.resources_destroy)(self.res) };
    unsafe { (self.api.stream_destroy)(self.stream) };
  }
}

// ---------------------------------------------------------------- the matrix

/// Device buffers reused from search to search, grown when a batch needs more.
#[derive(Default)]
struct Scratch {
  queries: Option<DeviceBuf>,
  neighbors: Option<DeviceBuf>,
  distances: Option<DeviceBuf>,
  bitmap: Option<DeviceBuf>,
}

impl Scratch {
  fn ensure(device: &Device, slot: &mut Option<DeviceBuf>, bytes: usize) -> Result<*mut c_void, String> {
    if slot.as_ref().is_none_or(|b| b.bytes < bytes) {
      if let Some(old) = slot.take() {
        device.release(&old);
      }
      *slot = Some(device.alloc(bytes)?);
    }
    Ok(slot.as_ref().expect("allocated").ptr)
  }
}

struct Inner {
  device: Device,
  rows: DeviceBuf,
  index: Index,
  scratch: Scratch,
}

/// A query's rows `(row, inner product)` best first, or why the device failed.
type Answer = Result<Vec<(usize, f32)>, String>;

/// One caller's query, waiting to be answered in some caller's batch.
struct Request {
  query: Vec<u16>,
  take: usize,
  admitted: Option<Vec<u32>>,
  answer: Mutex<Option<Answer>>,
}

/// A row matrix resident on the GPU with its exact (brute-force) inner-product index.
///
/// Concurrent searches are combined: each caller queues its query, and whoever holds the
/// device next answers every queued query in one batch, so many agents' queries cost
/// about one device round trip instead of one each.
pub struct DeviceMatrix {
  inner: Mutex<Inner>,
  queue: Mutex<Vec<std::sync::Arc<Request>>>,
  n: usize,
  dim: usize,
}

// The raw handles are only touched under the mutex.
unsafe impl Send for DeviceMatrix {}
unsafe impl Sync for DeviceMatrix {}

/// Most queries answered in one device call.
const MAX_BATCH: usize = 64;

impl DeviceMatrix {
  /// Upload `n × dim` f16 rows (IEEE half bits, row-major) and build the index.
  pub fn upload(halves: &[u16], dim: usize) -> Result<DeviceMatrix, String> {
    if dim == 0 || halves.len() % dim != 0 || halves.is_empty() {
      return Err(String::from("cuVS: empty or ragged matrix"));
    }
    let n = halves.len() / dim;
    let device = Device::new()?;
    let rows = device.alloc(halves.len() * 2)?;
    let shape = [n as i64, dim as i64];
    let built = (|| {
      device.copy((halves.as_ptr() as *mut c_void, DL_CPU), (rows.ptr, DL_CUDA), (DL_FLOAT, 16), &shape)?;
      let mut index: Index = std::ptr::null_mut();
      device.api.check(unsafe { (device.api.index_create)(&mut index) }, "index")?;
      let mut s = shape.to_vec();
      let mut dataset = tensor(rows.ptr, DL_CUDA, DL_FLOAT, 16, &mut s);
      let status = unsafe { (device.api.build)(device.res, &mut dataset, INNER_PRODUCT, 0.0, index) };
      if let Err(e) = device.api.check(status, "build") {
        unsafe { (device.api.index_destroy)(index) };
        return Err(e);
      }
      device.sync()?;
      Ok(index)
    })();
    match built {
      Ok(index) => Ok(DeviceMatrix {
        inner: Mutex::new(Inner { device, rows, index, scratch: Scratch::default() }),
        queue: Mutex::new(Vec::new()),
        n,
        dim,
      }),
      Err(e) => {
        device.release(&rows);
        Err(e)
      }
    }
  }

  pub fn len(&self) -> usize {
    self.n
  }

  pub fn is_empty(&self) -> bool {
    self.n == 0
  }

  /// Device bytes the matrix holds (rows only; the index adds no copy of them).
  pub fn bytes(&self) -> usize {
    self.n * self.dim * 2
  }

  /// The `take` admitted rows with the largest inner product with `query`, as
  /// `(row, f32 inner product from the device)`, best first. `admitted` is one bit per
  /// row (bit `r % 32` of word `r / 32`, set = admitted), or `None` for every row.
  pub fn search(&self, query: &[f32], take: usize, admitted: Option<&[u32]>) -> Result<Vec<(usize, f32)>, String> {
    if query.len() != self.dim || take == 0 {
      return Ok(Vec::new());
    }
    let words = self.n.div_ceil(32);
    let request = std::sync::Arc::new(Request {
      query: query.iter().map(|&v| f32_to_f16_bits(v)).collect(),
      take: take.min(self.n),
      admitted: admitted.filter(|bits| bits.len() >= words).map(|bits| bits[..words].to_vec()),
      answer: Mutex::new(None),
    });
    self.queue.lock().unwrap_or_else(|p| p.into_inner()).push(request.clone());
    loop {
      if let Some(answer) = request.answer.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return answer;
      }
      let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
      // A caller that held the device before may have answered this request.
      if let Some(answer) = request.answer.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return answer;
      }
      let batch: Vec<std::sync::Arc<Request>> = {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        let cut = queue.len().min(MAX_BATCH);
        queue.drain(..cut).collect()
      };
      if batch.is_empty() {
        continue;
      }
      let answers = self.run(&mut inner, &batch);
      for (req, answer) in batch.iter().zip(answers) {
        *req.answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(answer);
      }
    }
  }

  /// One device call for `batch`: every query against every row, at the batch's
  /// largest `take`, each query's own admitted rows as its row of the bitmap.
  fn run(&self, inner: &mut Inner, batch: &[std::sync::Arc<Request>]) -> Vec<Result<Vec<(usize, f32)>, String>> {
    let (b, n, dim) = (batch.len(), self.n, self.dim);
    let k = batch.iter().map(|r| r.take).max().unwrap_or(1);
    let filtered = batch.iter().any(|r| r.admitted.is_some());
    let Inner { device, index, scratch, .. } = inner;
    let result = (|| -> Result<(Vec<i64>, Vec<f32>), String> {
      let qptr = Scratch::ensure(device, &mut scratch.queries, b * dim * 2)?;
      let nptr = Scratch::ensure(device, &mut scratch.neighbors, b * k * 8)?;
      let dptr = Scratch::ensure(device, &mut scratch.distances, b * k * 4)?;
      let queries: Vec<u16> = batch.iter().flat_map(|r| r.query.iter().copied()).collect();
      device.copy((queries.as_ptr() as *mut c_void, DL_CPU), (qptr, DL_CUDA), (DL_FLOAT, 16), &[b as i64, dim as i64])?;
      let bitwords = (b * n).div_ceil(32);
      let mut fshape = [bitwords as i64];
      let mut bitmap;
      let filter = if filtered {
        // Query i's bits start at bit i·n of one flat bitset.
        let mut bits = vec![0u32; bitwords];
        let words = n.div_ceil(32);
        let tail = if n % 32 == 0 { u32::MAX } else { (1u32 << (n % 32)) - 1 };
        for (i, r) in batch.iter().enumerate() {
          let base = i * n;
          let (at, shift) = (base / 32, base % 32);
          for w in 0..words {
            let mut v = r.admitted.as_ref().map_or(u32::MAX, |a| a[w]);
            if w + 1 == words {
              v &= tail;
            }
            bits[at + w] |= v << shift;
            if shift != 0 && at + w + 1 < bitwords {
              bits[at + w + 1] |= v >> (32 - shift);
            }
          }
        }
        let fptr = Scratch::ensure(device, &mut scratch.bitmap, bitwords * 4)?;
        device.copy((bits.as_ptr() as *mut c_void, DL_CPU), (fptr, DL_CUDA), (DL_UINT, 32), &[bitwords as i64])?;
        bitmap = tensor(fptr, DL_CUDA, DL_UINT, 32, &mut fshape);
        Filter { addr: &mut bitmap as *mut DlManagedTensor as usize, kind: BITMAP }
      } else {
        Filter { addr: 0, kind: NO_FILTER }
      };
      let (mut qs, mut ns, mut ds) = ([b as i64, dim as i64], [b as i64, k as i64], [b as i64, k as i64]);
      let mut q = tensor(qptr, DL_CUDA, DL_FLOAT, 16, &mut qs);
      let mut nb = tensor(nptr, DL_CUDA, DL_INT, 64, &mut ns);
      let mut ds_t = tensor(dptr, DL_CUDA, DL_FLOAT, 32, &mut ds);
      let status = unsafe { (device.api.search)(device.res, *index, &mut q, &mut nb, &mut ds_t, filter) };
      device.api.check(status, "search")?;
      let mut ids = vec![0i64; b * k];
      let mut dist = vec![0f32; b * k];
      device.copy((nptr, DL_CUDA), (ids.as_mut_ptr() as *mut c_void, DL_CPU), (DL_INT, 64), &[b as i64, k as i64])?;
      device.copy((dptr, DL_CUDA), (dist.as_mut_ptr() as *mut c_void, DL_CPU), (DL_FLOAT, 32), &[b as i64, k as i64])?;
      device.sync()?;
      Ok((ids, dist))
    })();
    match result {
      Err(e) => batch.iter().map(|_| Err(e.clone())).collect(),
      Ok((ids, dist)) => batch
        .iter()
        .enumerate()
        .map(|(i, r)| {
          let admits = |row: usize| r.admitted.as_ref().is_none_or(|a| a[row / 32] >> (row % 32) & 1 == 1);
          Ok(
            ids[i * k..(i + 1) * k]
              .iter()
              .zip(&dist[i * k..(i + 1) * k])
              .filter(|&(&id, d)| id >= 0 && (id as usize) < n && d.is_finite() && admits(id as usize))
              .map(|(&id, &d)| (id as usize, d))
              .take(r.take)
              .collect(),
          )
        })
        .collect(),
    }
  }
}

impl Drop for DeviceMatrix {
  fn drop(&mut self) {
    let inner = self.inner.get_mut().unwrap_or_else(|p| p.into_inner());
    unsafe { (inner.device.api.index_destroy)(inner.index) };
    let Inner { device, rows, scratch, .. } = inner;
    for buf in [scratch.queries.take(), scratch.neighbors.take(), scratch.distances.take(), scratch.bitmap.take()].into_iter().flatten() {
      device.release(&buf);
    }
    device.release(rows);
  }
}

