//! A thin wrapper around ncnn, the neural network engine behind upscaling.
//!
//! The library is loaded when it is first needed, so the program starts and
//! converts everything else without it. ncnn has a C interface for networks and
//! pictures, but the graphics card is only reachable through C++ functions,
//! which are looked up by their mangled names.

use crate::upscale::Scale;
use anyhow::{Result, anyhow, bail};
use libloading::Library;
use std::ffi::{c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// The network wants the whole picture to have this many planes.
const PLANES: usize = 3;

/// ncnn keeps pointers into the weights, so they must live as long as the
/// program, and the file format wants them aligned.
#[repr(C, align(16))]
struct Aligned<T: ?Sized>(T);

static WEIGHTS_2X: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/models/upscale-2x.bin"));
static WEIGHTS_4X: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/models/upscale-4x.bin"));
/// The text of a network ends with a zero, as ncnn reads it like a C string.
static PARAMS_2X: &str = concat!(include_str!("../assets/models/upscale-2x.param"), "\0");
static PARAMS_4X: &str = concat!(include_str!("../assets/models/upscale-4x.param"), "\0");

type Ptr = *mut c_void;

/// Every function that is used, found once and kept for the whole process.
struct Functions {
    net_create: unsafe extern "C" fn() -> Ptr,
    net_destroy: unsafe extern "C" fn(Ptr),
    net_set_option: unsafe extern "C" fn(Ptr, Ptr),
    net_set_vulkan_device: unsafe extern "C" fn(Ptr, c_int),
    net_load_param: unsafe extern "C" fn(Ptr, *const c_char) -> c_int,
    net_load_model: unsafe extern "C" fn(Ptr, *const u8) -> usize,
    option_create: unsafe extern "C" fn() -> Ptr,
    option_destroy: unsafe extern "C" fn(Ptr),
    option_set_threads: unsafe extern "C" fn(Ptr, c_int),
    option_set_vulkan: unsafe extern "C" fn(Ptr, c_int),
    option_set_fp16_arithmetic: unsafe extern "C" fn(Ptr, c_int),
    option_set_winograd: unsafe extern "C" fn(Ptr, c_int),
    option_set_blob_allocator: unsafe extern "C" fn(Ptr, Ptr),
    allocator_create_pool: unsafe extern "C" fn() -> Ptr,
    allocator_destroy: unsafe extern "C" fn(Ptr),
    extractor_create: unsafe extern "C" fn(Ptr) -> Ptr,
    extractor_destroy: unsafe extern "C" fn(Ptr),
    extractor_input: unsafe extern "C" fn(Ptr, *const c_char, Ptr) -> c_int,
    extractor_extract: unsafe extern "C" fn(Ptr, *const c_char, *mut Ptr) -> c_int,
    mat_create_3d: unsafe extern "C" fn(c_int, c_int, c_int, Ptr) -> Ptr,
    mat_destroy: unsafe extern "C" fn(Ptr),
    mat_dims: unsafe extern "C" fn(Ptr) -> c_int,
    mat_w: unsafe extern "C" fn(Ptr) -> c_int,
    mat_h: unsafe extern "C" fn(Ptr) -> c_int,
    mat_c: unsafe extern "C" fn(Ptr) -> c_int,
    mat_elemsize: unsafe extern "C" fn(Ptr) -> usize,
    mat_elempack: unsafe extern "C" fn(Ptr) -> c_int,
    mat_channel_data: unsafe extern "C" fn(Ptr, c_int) -> Ptr,
    // The graphics card. `None` when the library does not have them.
    create_gpu_instance: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
    destroy_gpu_instance: Option<unsafe extern "C" fn()>,
    gpu_count: Option<unsafe extern "C" fn() -> c_int>,
    default_gpu_index: Option<unsafe extern "C" fn() -> c_int>,
    gpu_info: Option<unsafe extern "C" fn(c_int) -> *const c_void>,
    gpu_type: Option<unsafe extern "C" fn(*const c_void) -> c_int>,
    gpu_device: Option<unsafe extern "C" fn(c_int) -> *const c_void>,
    heap_budget: Option<unsafe extern "C" fn(*const c_void) -> u32>,
    physical_cpu_count: Option<unsafe extern "C" fn() -> c_int>,
    vendor_id: Option<unsafe extern "C" fn(*const c_void) -> u32>,
    cooperative_matrix: Option<unsafe extern "C" fn(*const c_void) -> bool>,
    pool_size_drop_threshold: Option<unsafe extern "C" fn(Ptr, usize)>,
}

impl Functions {
    fn find(library: &Library) -> Result<Self> {
        // SAFETY: each type is what the header of the library declares.
        unsafe {
            let required = |name: &str| anyhow!("The upscaler is missing {name}.");
            macro_rules! need {
                ($name:literal) => {
                    *library
                        .get(concat!($name, "\0").as_bytes())
                        .map_err(|_| required($name))?
                };
            }
            macro_rules! optional {
                ($name:literal) => {
                    library
                        .get(concat!($name, "\0").as_bytes())
                        .ok()
                        .map(|symbol| *symbol)
                };
            }
            Ok(Self {
                net_create: need!("ncnn_net_create"),
                net_destroy: need!("ncnn_net_destroy"),
                net_set_option: need!("ncnn_net_set_option"),
                net_set_vulkan_device: need!("ncnn_net_set_vulkan_device"),
                net_load_param: need!("ncnn_net_load_param_memory"),
                net_load_model: need!("ncnn_net_load_model_memory"),
                option_create: need!("ncnn_option_create"),
                option_destroy: need!("ncnn_option_destroy"),
                option_set_threads: need!("ncnn_option_set_num_threads"),
                option_set_vulkan: need!("ncnn_option_set_use_vulkan_compute"),
                option_set_fp16_arithmetic: need!("ncnn_option_set_use_fp16_arithmetic"),
                option_set_winograd: need!("ncnn_option_set_use_winograd_convolution"),
                option_set_blob_allocator: need!("ncnn_option_set_blob_allocator"),
                allocator_create_pool: need!("ncnn_allocator_create_pool_allocator"),
                allocator_destroy: need!("ncnn_allocator_destroy"),
                extractor_create: need!("ncnn_extractor_create"),
                extractor_destroy: need!("ncnn_extractor_destroy"),
                extractor_input: need!("ncnn_extractor_input"),
                extractor_extract: need!("ncnn_extractor_extract"),
                mat_create_3d: need!("ncnn_mat_create_3d"),
                mat_destroy: need!("ncnn_mat_destroy"),
                mat_dims: need!("ncnn_mat_get_dims"),
                mat_w: need!("ncnn_mat_get_w"),
                mat_h: need!("ncnn_mat_get_h"),
                mat_c: need!("ncnn_mat_get_c"),
                mat_elemsize: need!("ncnn_mat_get_elemsize"),
                mat_elempack: need!("ncnn_mat_get_elempack"),
                mat_channel_data: need!("ncnn_mat_get_channel_data"),
                create_gpu_instance: optional!("_ZN4ncnn19create_gpu_instanceEPKc"),
                destroy_gpu_instance: optional!("_ZN4ncnn20destroy_gpu_instanceEv"),
                gpu_count: optional!("_ZN4ncnn13get_gpu_countEv"),
                default_gpu_index: optional!("_ZN4ncnn21get_default_gpu_indexEv"),
                gpu_info: optional!("_ZN4ncnn12get_gpu_infoEi"),
                gpu_type: optional!("_ZNK4ncnn7GpuInfo4typeEv"),
                gpu_device: optional!("_ZN4ncnn14get_gpu_deviceEi"),
                heap_budget: optional!("_ZNK4ncnn12VulkanDevice15get_heap_budgetEv"),
                physical_cpu_count: optional!("_ZN4ncnn22get_physical_cpu_countEv"),
                vendor_id: optional!("_ZNK4ncnn7GpuInfo9vendor_idEv"),
                cooperative_matrix: optional!("_ZNK4ncnn7GpuInfo26support_cooperative_matrixEv"),
                pool_size_drop_threshold: optional!(
                    "_ZN4ncnn13PoolAllocator23set_size_drop_thresholdEm"
                ),
            })
        }
    }
}

/// Where the library may be: next to the program in an AppImage, in the
/// folder of the build tools while developing, or on the system.
fn candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    // `current_exe` resolves the AppRun link to usr/bin.
    if let Some(bin) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("../lib/libncnn.so.1")))
    {
        paths.push(bin);
    }
    #[cfg(any(debug_assertions, test))]
    paths.push(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/.appimage-tools/ncnn/libncnn.so.1"
        )
        .into(),
    );
    paths.push("libncnn.so.1".into());
    paths
}

/// The library, or why it is not usable. Loaded once and never unloaded.
fn functions() -> Result<&'static Functions> {
    static FUNCTIONS: OnceLock<Result<Functions, String>> = OnceLock::new();
    let loaded = FUNCTIONS.get_or_init(|| {
        let library = candidates().into_iter().find_map(|path| {
            // SAFETY: loading runs the library's start-up code, which is
            // ordinary C++ initialisation.
            unsafe { Library::new(path).ok() }
        });
        let library = library.ok_or_else(|| "The upscaler is missing (libncnn).".to_string())?;
        let found = Functions::find(&library).map_err(|err| err.to_string());
        // The functions must stay valid, so the library is never unloaded.
        std::mem::forget(library);
        crate::job::keep_program_in_memory();
        found
    });
    loaded.as_ref().map_err(|message| anyhow!("{message}"))
}

/// Whether the engine can be loaded at all.
#[cfg(test)]
pub fn available() -> bool {
    functions().is_ok()
}

/// What kind of graphics card is used. The memory of an integrated one is shared
/// with the processor, and it is much slower.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GpuKind {
    Discrete,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Gpu {
    index: c_int,
    pub kind: GpuKind,
    /// How much graphics memory may be used, in bytes.
    pub memory: u64,
    /// An NVIDIA card with cooperative matrices (tensor cores).
    pub matrix_cores: bool,
}

/// The graphics instance of ncnn is shared by everything in the process and has
/// to be destroyed before the process ends, or the drivers crash while exiting.
/// So it is counted: the last `Engine` to go destroys it.
struct Instance {
    users: usize,
    created: bool,
    gpu: Option<Gpu>,
}

static INSTANCE: Mutex<Instance> = Mutex::new(Instance {
    users: 0,
    created: false,
    gpu: None,
});

/// Keeps the graphics instance alive. Everything that uses it holds one, and
/// has to be gone before the last `Engine` is.
pub struct Engine {
    functions: &'static Functions,
    gpu: Option<Gpu>,
}

impl Engine {
    pub fn start() -> Result<Self> {
        let functions = functions()?;
        let mut instance = INSTANCE.lock().unwrap_or_else(|err| err.into_inner());
        if instance.users == 0 {
            instance.gpu = None;
            instance.created = false;
            if let Some(create) = functions.create_gpu_instance {
                // SAFETY: a null path means the standard driver.
                instance.created = unsafe { create(std::ptr::null()) } == 0;
            }
            if instance.created {
                instance.gpu = default_gpu(functions);
            }
        }
        instance.users += 1;
        Ok(Self {
            functions,
            gpu: instance.gpu,
        })
    }

    /// The graphics card to use. `None` when there is none that is better than
    /// the processor.
    pub fn gpu(&self) -> Option<Gpu> {
        self.gpu
    }

    /// Threads for the processor: as many as it has real cores, since the
    /// network cannot use the virtual ones.
    pub fn cpu_threads(&self) -> usize {
        let cores = self.functions.physical_cpu_count.map_or(0, |count| {
            // SAFETY: takes nothing.
            unsafe { count() }
        });
        usize::try_from(cores)
            .ok()
            .filter(|cores| *cores > 0)
            .or_else(|| std::thread::available_parallelism().ok().map(Into::into))
            .unwrap_or(1)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let mut instance = INSTANCE.lock().unwrap_or_else(|err| err.into_inner());
        instance.users -= 1;
        if instance.users == 0 && instance.created {
            instance.created = false;
            instance.gpu = None;
            if let Some(destroy) = self.functions.destroy_gpu_instance {
                // SAFETY: nothing uses the instance any more.
                unsafe { destroy() };
            }
        }
    }
}

/// The default graphics card, unless it is the processor in disguise.
fn default_gpu(functions: &Functions) -> Option<Gpu> {
    // SAFETY: the functions are only called after the instance was created, with
    // an index that the library has just given.
    unsafe {
        let count = functions.gpu_count?();
        let index = functions.default_gpu_index?();
        if count <= 0 || !(0..count).contains(&index) {
            return None;
        }
        let info = functions.gpu_info?(index);
        let kind = functions.gpu_type?(info);
        // 0 is discrete, 1 integrated, 2 virtual and 3 a processor.
        if kind == 3 {
            return None;
        }
        let device = functions.gpu_device?(index);
        let megabytes = if device.is_null() {
            0
        } else {
            functions.heap_budget?(device)
        };
        // Missing symbols only mean that the fast path is not used.
        let matrix_cores = match (functions.vendor_id, functions.cooperative_matrix) {
            (Some(vendor), Some(matrix)) => vendor(info) == 0x10de && matrix(info),
            _ => false,
        };
        Some(Gpu {
            index,
            kind: if kind == 0 {
                GpuKind::Discrete
            } else {
                GpuKind::Other
            },
            memory: u64::from(megabytes) << 20,
            matrix_cores,
        })
    }
}

/// A network that makes a picture larger.
pub struct Net {
    functions: &'static Functions,
    raw: Ptr,
    scale: usize,
    gpu: Option<Gpu>,
    /// Memory for the mats, only on the graphics card. After `raw`, which has
    /// to be destroyed first, and it outlives every mat that came from it.
    pool: Option<Arc<Pool>>,
    /// After `raw`, which has to be destroyed first.
    _engine: Engine,
}

// SAFETY: ncnn is built for several threads to run one network, each with an
// extractor of its own, which is what `run` does.
unsafe impl Send for Net {}
unsafe impl Sync for Net {}

impl Net {
    /// Loads the network on the graphics card if `gpu` and there is one, and on
    /// the processor if not or if that does not work.
    pub fn load(scale: Scale, gpu: bool) -> Result<Self> {
        let engine = Engine::start()?;
        let card = engine.gpu().filter(|_| gpu);
        if let Some(card) = card
            && let Ok(net) = Self::load_on(scale, Some(card))
        {
            return Ok(net);
        }
        Self::load_on(scale, None)
    }

    fn load_on(scale: Scale, gpu: Option<Gpu>) -> Result<Self> {
        let engine = Engine::start()?;
        let functions = engine.functions;
        let (params, weights) = match scale {
            Scale::Two => (PARAMS_2X, &WEIGHTS_2X.0),
            Scale::Four => (PARAMS_4X, &WEIGHTS_4X.0),
        };
        // SAFETY: the pointers come from ncnn and are checked before use. The
        // text and the weights are static.
        unsafe {
            let raw = (functions.net_create)();
            if raw.is_null() {
                bail!("The upscaler could not start.");
            }
            // The idle threads of OpenMP spin, which would steal from the
            // graphics card's driver thread.
            let threads = if gpu.is_some() {
                1
            } else {
                engine.cpu_threads()
            };
            let pool = gpu.and_then(|_| Pool::new(functions)).map(Arc::new);
            let option = (functions.option_create)();
            if !option.is_null() {
                (functions.option_set_threads)(option, threads as c_int);
                (functions.option_set_vulkan)(option, c_int::from(gpu.is_some()));
                // Without Winograd ncnn multiplies on the matrix cores, about
                // 25% faster there, but twice as slow on cards without them.
                // 16-bit arithmetic made stripes only because the layers after
                // the last convolution calculated coordinates in 16 bits; the
                // .param files exclude those layers.
                let fast = gpu.is_some_and(|gpu| gpu.matrix_cores);
                if fast {
                    (functions.option_set_winograd)(option, 0);
                }
                (functions.option_set_fp16_arithmetic)(option, c_int::from(fast));
                if let Some(pool) = &pool {
                    (functions.option_set_blob_allocator)(option, pool.raw);
                }
                (functions.net_set_option)(raw, option);
                (functions.option_destroy)(option);
            }
            if let Some(gpu) = gpu {
                (functions.net_set_vulkan_device)(raw, gpu.index);
            }
            let loaded = (functions.net_load_param)(raw, params.as_ptr().cast()) == 0
                && (functions.net_load_model)(raw, weights.as_ptr()) != 0;
            if !loaded {
                (functions.net_destroy)(raw);
                bail!("The upscaler could not load its network.");
            }
            Ok(Self {
                functions,
                raw,
                scale: scale.factor(),
                gpu,
                pool,
                _engine: engine,
            })
        }
    }

    /// The graphics card that runs the network, `None` for the processor.
    pub fn gpu(&self) -> Option<Gpu> {
        self.gpu
    }

    /// A mat for a picture of this size, to be filled before `run`.
    pub fn input(&self, width: usize, height: usize) -> Result<Input> {
        let (w, h) = (c_int::try_from(width), c_int::try_from(height));
        let (Ok(w), Ok(h), true) = (w, h, width > 0 && height > 0) else {
            bail!("The upscaler was given a picture of the wrong size.");
        };
        let functions = self.functions;
        let allocator = self.pool.as_ref().map_or(std::ptr::null_mut(), |p| p.raw);
        // SAFETY: the allocator is alive, as the mat holds the pool.
        let mat = unsafe { (functions.mat_create_3d)(w, h, PLANES as c_int, allocator) };
        if mat.is_null() {
            bail!("The upscaler ran out of memory.");
        }
        Ok(Input {
            functions,
            mat,
            width,
            height,
            _pool: self.pool.clone(),
        })
    }

    /// Makes `input` `scale` times larger. Several threads may call it at once.
    pub fn run(&self, input: &Input) -> Result<Output> {
        let functions = self.functions;
        let (width, height) = (input.width, input.height);
        // SAFETY: the extractor is destroyed on every path, and the input
        // outlives it.
        unsafe {
            let extractor = (functions.extractor_create)(self.raw);
            let mut result: Ptr = std::ptr::null_mut();
            let code = if extractor.is_null() {
                -1
            } else {
                match (functions.extractor_input)(extractor, c"data".as_ptr(), input.mat) {
                    0 => (functions.extractor_extract)(extractor, c"output".as_ptr(), &mut result),
                    code => code,
                }
            };
            if !extractor.is_null() {
                (functions.extractor_destroy)(extractor);
            }
            let output = Output {
                functions,
                mat: result,
                width: width * self.scale,
                height: height * self.scale,
                _pool: self.pool.clone(),
            };
            if code != 0 || output.mat.is_null() {
                bail!("The upscaler failed ({code}).");
            }
            output.check()?;
            Ok(output)
        }
    }
}

/// Memory that ncnn keeps for the next mats, which saves the cost of fresh
/// pages on every frame.
struct Pool {
    functions: &'static Functions,
    raw: Ptr,
}

// SAFETY: the pool allocator of ncnn locks its lists.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Pool {
    /// `None` when ncnn cannot make one.
    fn new(functions: &'static Functions) -> Option<Self> {
        // SAFETY: the struct that is returned starts with its `this` pointer,
        // which is what the C++ method wants.
        unsafe {
            let raw = (functions.allocator_create_pool)();
            if raw.is_null() {
                return None;
            }
            if let Some(set) = functions.pool_size_drop_threshold {
                // Few unused buffers are kept.
                set(*raw.cast::<Ptr>(), 4);
            }
            Some(Self { functions, raw })
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: every mat and the net that use it hold this pool.
        unsafe { (self.functions.allocator_destroy)(self.raw) };
    }
}

/// The picture to make larger: three planes that are filled by the caller.
pub struct Input {
    functions: &'static Functions,
    mat: Ptr,
    width: usize,
    height: usize,
    /// Keeps the memory of the mat valid until it is destroyed.
    _pool: Option<Arc<Pool>>,
}

// SAFETY: the memory is owned by this value.
unsafe impl Send for Input {}

impl Input {
    /// The three planes, each `width * height` floats, row after row. The mat
    /// is not cleared, so every element has to be written before `run`.
    pub fn planes(&mut self) -> [&mut [f32]; PLANES] {
        let len = self.width * self.height;
        std::array::from_fn(|index| {
            // SAFETY: the mat was made as 3D with this size and 4-byte
            // elements, so each channel has at least `len` floats. The planes
            // are padded, so they do not overlap, and `&mut self` stops other
            // access.
            unsafe {
                let data = (self.functions.mat_channel_data)(self.mat, index as c_int);
                std::slice::from_raw_parts_mut(data.cast::<f32>(), len)
            }
        })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: the mat is owned by this value.
        unsafe { (self.functions.mat_destroy)(self.mat) };
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        // SAFETY: the network is not used any more. The graphics instance goes
        // later, when `_engine` is dropped.
        unsafe { (self.functions.net_destroy)(self.raw) };
    }
}

/// The result of one run: three planes of the size that was asked for.
pub struct Output {
    functions: &'static Functions,
    mat: Ptr,
    pub width: usize,
    pub height: usize,
    _pool: Option<Arc<Pool>>,
}

// SAFETY: the memory is owned by this value and only read.
unsafe impl Send for Output {}

impl Output {
    /// Looks at what ncnn made, before the planes are read.
    fn check(&self) -> Result<()> {
        let f = self.functions;
        // SAFETY: `mat` is a valid mat.
        let found = unsafe {
            (
                (f.mat_dims)(self.mat),
                (f.mat_w)(self.mat) as usize,
                (f.mat_h)(self.mat) as usize,
                (f.mat_c)(self.mat) as usize,
                (f.mat_elemsize)(self.mat),
                (f.mat_elempack)(self.mat),
            )
        };
        if found != (3, self.width, self.height, PLANES, size_of::<f32>(), 1) {
            bail!("The upscaler made a picture of an unexpected kind.");
        }
        Ok(())
    }

    /// One plane, row after row, without the padding that ncnn adds after it.
    pub fn plane(&self, index: usize) -> &[f32] {
        assert!(index < PLANES);
        // SAFETY: `check` made sure that the plane has this many floats, and it
        // lives as long as the mat.
        unsafe {
            let data = (self.functions.mat_channel_data)(self.mat, index as c_int);
            std::slice::from_raw_parts(data.cast::<f32>(), self.width * self.height)
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.mat.is_null() {
            // SAFETY: the mat is owned by this value.
            unsafe { (self.functions.mat_destroy)(self.mat) };
        }
    }
}
