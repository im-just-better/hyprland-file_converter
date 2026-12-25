//! A thin wrapper around ncnn, the neural network engine behind upscaling.
//!
//! The library is loaded when it is first needed, so the program starts and
//! converts everything else without it. ncnn has a C interface for networks and
//! pictures, but the graphics card is only reachable through C++ functions,
//! which are looked up by their mangled names.

use crate::upscale::Scale;
use anyhow::{Result, anyhow, bail};
use libloading::Library;
use nix::fcntl::{Flock, FlockArg};
use std::ffi::{c_char, c_int, c_void};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
    device_id: Option<unsafe extern "C" fn(*const c_void) -> u32>,
    device_name: Option<unsafe extern "C" fn(*const c_void) -> *const c_char>,
    driver_id: Option<unsafe extern "C" fn(*const c_void) -> u32>,
    driver_version: Option<unsafe extern "C" fn(*const c_void) -> u32>,
    fp16_arithmetic: Option<unsafe extern "C" fn(*const c_void) -> bool>,
    cooperative_matrix: Option<unsafe extern "C" fn(*const c_void) -> bool>,
    version: Option<unsafe extern "C" fn() -> *const c_char>,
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
                device_id: optional!("_ZNK4ncnn7GpuInfo9device_idEv"),
                device_name: optional!("_ZNK4ncnn7GpuInfo11device_nameEv"),
                driver_id: optional!("_ZNK4ncnn7GpuInfo9driver_idEv"),
                driver_version: optional!("_ZNK4ncnn7GpuInfo14driver_versionEv"),
                fp16_arithmetic: optional!("_ZNK4ncnn7GpuInfo23support_fp16_arithmeticEv"),
                cooperative_matrix: optional!("_ZNK4ncnn7GpuInfo26support_cooperative_matrixEv"),
                version: optional!("ncnn_version"),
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

/// What kind of graphics card it is. The memory of an integrated one is shared
/// with the processor, and it is much slower. A processor that pretends to be a
/// card (a software driver) is never used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GpuKind {
    Discrete,
    Integrated,
    Virtual,
    Processor,
}

/// How ncnn is told to calculate on the card. Which one is right depends on the
/// card and its driver, so `tuning` finds it by trying.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    pub winograd: bool,
    /// 16-bit arithmetic (`fp16_arithmetic`).
    pub half: bool,
}

impl Settings {
    /// Winograd is twice as fast on most cards, and 32 bits is what everything
    /// supports. The layers after the last convolution have `31=1` in the
    /// `.param` files, which keeps them at 32 bits whatever is set: coordinates
    /// in 16 bits drew stripes far from the origin.
    pub const SAFE: Self = Self {
        winograd: true,
        half: false,
    };
    pub const HALF: Self = Self {
        winograd: true,
        half: true,
    };
    /// Without Winograd ncnn multiplies on the matrix cores, about 25% faster
    /// where there are any, but twice as slow on cards without them.
    pub const MATRIX: Self = Self {
        winograd: false,
        half: true,
    };

    pub fn name(self) -> &'static str {
        match self {
            Self::SAFE => "safe",
            Self::HALF => "half",
            Self::MATRIX => "matrix",
            _ => "other",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::SAFE, Self::HALF, Self::MATRIX]
            .into_iter()
            .find(|settings| settings.name() == name)
    }
}

/// Who made the Vulkan driver (`VkDriverId`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Driver {
    AmdProprietary,
    Amdvlk,
    Radv,
    Nvidia,
    IntelMesa,
    Llvmpipe,
    Nvk,
    Other(u32),
}

impl Driver {
    pub fn from_id(id: u32) -> Self {
        match id {
            1 => Self::AmdProprietary,
            2 => Self::Amdvlk,
            3 => Self::Radv,
            4 => Self::Nvidia,
            6 => Self::IntelMesa,
            13 => Self::Llvmpipe,
            24 => Self::Nvk,
            other => Self::Other(other),
        }
    }
}

impl std::fmt::Display for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AmdProprietary => write!(f, "AMDGPU-PRO"),
            Self::Amdvlk => write!(f, "AMDVLK"),
            Self::Radv => write!(f, "RADV (Mesa)"),
            Self::Nvidia => write!(f, "NVIDIA"),
            Self::IntelMesa => write!(f, "ANV (Mesa)"),
            Self::Llvmpipe => write!(f, "llvmpipe (Mesa)"),
            Self::Nvk => write!(f, "NVK (Mesa)"),
            Self::Other(id) => write!(f, "driver {id}"),
        }
    }
}

/// The version of a driver as people write it. NVIDIA packs it as 10, 8 and 8
/// bits (620.85.02); the others use the Vulkan way, 7, 10 and 12 bits.
pub fn version_text(driver: Driver, version: u32) -> String {
    if driver == Driver::Nvidia {
        format!(
            "{}.{:02}.{:02}",
            version >> 22,
            (version >> 14) & 0xff,
            (version >> 6) & 0xff
        )
    } else {
        format!(
            "{}.{}.{}",
            (version >> 22) & 0x7f,
            (version >> 12) & 0x3ff,
            version & 0xfff
        )
    }
}

#[derive(Clone, Debug)]
pub struct Gpu {
    pub index: c_int,
    pub kind: GpuKind,
    /// How much graphics memory may be used, in bytes. Only known for the card
    /// that is used, 0 for the others.
    pub memory: u64,
    pub vendor: u32,
    pub device: u32,
    pub name: String,
    pub driver: Driver,
    pub driver_version: u32,
    /// Supports 16-bit arithmetic.
    pub half: bool,
    /// Has cooperative matrices (and 16-bit arithmetic to use them with).
    pub matrix: bool,
}

impl Gpu {
    pub fn version_text(&self) -> String {
        version_text(self.driver, self.driver_version)
    }

    pub fn candidate(&self) -> Candidate {
        Candidate {
            kind: self.kind,
            vendor: self.vendor,
            device: self.device,
            driver: self.driver,
        }
    }
}

/// What `choose` knows of a card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub kind: GpuKind,
    pub vendor: u32,
    pub device: u32,
    pub driver: Driver,
}

/// Software drivers are for testing the pipeline only, and only in builds for
/// development.
fn software_allowed() -> bool {
    cfg!(any(test, debug_assertions))
        && std::env::var_os("HYPRLAND_CONVERTER_SOFTWARE_CARD").is_some_and(|value| value == "1")
}

/// Which of the cards to use, by its place in the list. ncnn's own choice
/// (`default`) unless that is a processor; then the best of the others:
/// discrete, integrated, virtual. A card that several drivers show (AMD with
/// RADV and AMDVLK installed) goes to the best driver.
pub fn choose(cards: &[Candidate], default: usize) -> Option<usize> {
    let allowed = |card: &Candidate| card.kind != GpuKind::Processor || software_allowed();
    let rank = |card: &Candidate| match card.kind {
        GpuKind::Discrete => 0,
        GpuKind::Integrated => 1,
        GpuKind::Virtual => 2,
        GpuKind::Processor => 3,
    };
    let start = cards
        .get(default)
        .filter(|card| allowed(card))
        .map(|_| default)
        .or_else(|| {
            (0..cards.len())
                .filter(|index| allowed(&cards[*index]))
                .min_by_key(|index| (rank(&cards[*index]), *index))
        })?;
    let first = cards[start];
    let driver_rank = |driver: Driver| match driver {
        Driver::Radv => 0,
        Driver::Amdvlk => 1,
        Driver::AmdProprietary => 2,
        _ => 3,
    };
    (0..cards.len())
        .filter(|index| {
            let card = &cards[*index];
            let same_card = card.kind != GpuKind::Processor
                && card.vendor == first.vendor
                && card.device == first.device;
            *index == start || (allowed(card) && same_card)
        })
        .min_by_key(|index| {
            (
                driver_rank(cards[*index].driver),
                usize::from(*index != start),
                *index,
            )
        })
}

/// Every card that may be tried, best first: the one `choose` takes, then the
/// other cards (discrete before integrated before virtual), then the same card
/// under its other drivers. For when the first one does not work.
pub fn order(cards: &[Candidate], default: usize) -> Vec<usize> {
    let Some(first) = choose(cards, default) else {
        return Vec::new();
    };
    let allowed = |card: &Candidate| card.kind != GpuKind::Processor || software_allowed();
    let rank = |card: &Candidate| match card.kind {
        GpuKind::Discrete => 0,
        GpuKind::Integrated => 1,
        GpuKind::Virtual => 2,
        GpuKind::Processor => 3,
    };
    let driver_rank = |driver: Driver| match driver {
        Driver::Radv => 0,
        Driver::Amdvlk => 1,
        Driver::AmdProprietary => 2,
        _ => 3,
    };
    let same = |index: usize| {
        let (card, chosen) = (&cards[index], &cards[first]);
        card.kind != GpuKind::Processor
            && card.vendor == chosen.vendor
            && card.device == chosen.device
    };
    let rest = |wanted: bool| {
        let mut list: Vec<usize> = (0..cards.len())
            .filter(|index| *index != first && allowed(&cards[*index]) && same(*index) == wanted)
            .collect();
        list.sort_by_key(|index| {
            (
                rank(&cards[*index]),
                driver_rank(cards[*index].driver),
                *index,
            )
        });
        list
    };
    let mut list = vec![first];
    list.extend(rest(false));
    list.extend(rest(true));
    list
}

/// The graphics instance of ncnn is shared by everything in the process and has
/// to be destroyed before the process ends, or the drivers crash while exiting.
/// So it is counted: the last `Engine` to go destroys it.
struct Instance {
    users: usize,
    created: bool,
    /// Every Vulkan device, processors too.
    cards: Vec<Gpu>,
    /// The ones to try, best first, without their memory.
    usable: Vec<Gpu>,
}

static INSTANCE: Mutex<Instance> = Mutex::new(Instance {
    users: 0,
    created: false,
    cards: Vec::new(),
    usable: Vec::new(),
});

/// Keeps the graphics instance alive. Everything that uses it holds one, and
/// has to be gone before the last `Engine` is.
pub struct Engine {
    functions: &'static Functions,
    cards: Vec<Gpu>,
    usable: Vec<Gpu>,
    /// Whether this one is counted in `INSTANCE`. The processor needs no
    /// instance, and must not load a graphics driver at all.
    counted: bool,
}

impl Engine {
    pub fn start() -> Result<Self> {
        let functions = functions()?;
        let mut instance = INSTANCE.lock().unwrap_or_else(|err| err.into_inner());
        if instance.users == 0 {
            instance.usable.clear();
            instance.cards.clear();
            instance.created = false;
            if let Some(create) = functions.create_gpu_instance {
                let _watch = crate::worker::watch(crate::worker::Limit::CardStart);
                crate::worker::break_at("start");
                // SAFETY: a null path means the standard driver.
                instance.created = unsafe { create(std::ptr::null()) } == 0;
            }
            if instance.created {
                let _watch = crate::worker::watch(crate::worker::Limit::CardStart);
                instance.cards = all_cards(functions);
                instance.usable = usable_cards(functions, &instance.cards);
            }
        }
        instance.users += 1;
        Ok(Self {
            functions,
            cards: instance.cards.clone(),
            usable: instance.usable.clone(),
            counted: true,
        })
    }

    /// For the processor: no graphics instance, so no graphics driver is loaded.
    pub fn processor() -> Result<Self> {
        Ok(Self {
            functions: functions()?,
            cards: Vec::new(),
            usable: Vec::new(),
            counted: false,
        })
    }

    /// The graphics card to use, with its memory. `None` when there is none
    /// that is better than the processor.
    pub fn gpu(&self) -> Option<Gpu> {
        self.usable.first().map(|gpu| self.with_memory(gpu))
    }

    /// The cards that may be tried, best first, without their memory (which
    /// opens the device): see `with_memory`.
    pub fn usable(&self) -> Vec<Gpu> {
        self.usable.clone()
    }

    /// The number that `gpu` has now: its old one when that is still the same
    /// card, as there may be two of a kind.
    fn find(&self, gpu: &Gpu) -> Option<c_int> {
        let same = |other: &&Gpu| other.candidate() == gpu.candidate() && other.name == gpu.name;
        let mut alike = self.cards.iter().filter(same).map(|other| other.index);
        alike
            .clone()
            .find(|index| *index == gpu.index)
            .or_else(|| alike.next())
    }

    /// `gpu` with the graphics memory that may be used filled in.
    pub fn with_memory(&self, gpu: &Gpu) -> Gpu {
        let mut gpu = gpu.clone();
        if gpu.memory == 0 && self.counted {
            let _watch = crate::worker::watch(crate::worker::Limit::CardStart);
            // SAFETY: the instance is alive, and the index is one that it counted.
            let megabytes = unsafe {
                let device = self
                    .functions
                    .gpu_device
                    .map_or(std::ptr::null(), |device| device(gpu.index));
                match self.functions.heap_budget {
                    Some(budget) if !device.is_null() => budget(device),
                    _ => 0,
                }
            };
            gpu.memory = u64::from(megabytes) << 20;
        }
        gpu
    }

    /// Every Vulkan device, also those that are not used.
    pub fn cards(&self) -> Vec<Gpu> {
        self.cards.clone()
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
        if !self.counted {
            return;
        }
        let mut instance = INSTANCE.lock().unwrap_or_else(|err| err.into_inner());
        instance.users -= 1;
        if instance.users == 0 && instance.created {
            instance.created = false;
            instance.usable.clear();
            instance.cards.clear();
            if let Some(destroy) = self.functions.destroy_gpu_instance {
                let _watch = crate::worker::watch(crate::worker::Limit::CardStart);
                // SAFETY: nothing uses the instance any more.
                unsafe { destroy() };
            }
        }
    }
}

/// The version of ncnn, empty when the library does not say.
pub fn version() -> String {
    let Ok(functions) = functions() else {
        return String::new();
    };
    functions.version.map_or_else(String::new, |version| {
        // SAFETY: returns a static C string.
        text(unsafe { version() })
    })
}

fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    // SAFETY: ncnn gives C strings that live as long as the library.
    unsafe { std::ffi::CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

/// What ncnn knows of every device. Missing functions only mean that less is
/// known of them, never that the card is missing.
fn all_cards(functions: &Functions) -> Vec<Gpu> {
    // SAFETY: the functions are only called after the instance was created, with
    // indexes that the library counts.
    unsafe {
        let Some(count) = functions.gpu_count.map(|count| count()) else {
            return Vec::new();
        };
        (0..count)
            .filter_map(|index| {
                let info = functions.gpu_info?(index);
                if info.is_null() {
                    return None;
                }
                let kind = match functions.gpu_type?(info) {
                    0 => GpuKind::Discrete,
                    1 => GpuKind::Integrated,
                    2 => GpuKind::Virtual,
                    _ => GpuKind::Processor,
                };
                let number = |read: Option<unsafe extern "C" fn(*const c_void) -> u32>| {
                    read.map_or(0, |read| read(info))
                };
                let flag = |read: Option<unsafe extern "C" fn(*const c_void) -> bool>| {
                    read.is_some_and(|read| read(info))
                };
                let half = flag(functions.fp16_arithmetic);
                Some(Gpu {
                    index,
                    kind,
                    memory: 0,
                    vendor: number(functions.vendor_id),
                    device: number(functions.device_id),
                    name: functions
                        .device_name
                        .map_or_else(String::new, |name| text(name(info))),
                    driver: Driver::from_id(number(functions.driver_id)),
                    driver_version: number(functions.driver_version),
                    half,
                    matrix: half && flag(functions.cooperative_matrix),
                })
            })
            .collect()
    }
}

/// The cards to try, in order, without their memory.
fn usable_cards(functions: &Functions, cards: &[Gpu]) -> Vec<Gpu> {
    // SAFETY: as above.
    let default = functions
        .default_gpu_index
        .map_or(0, |index| unsafe { index() });
    let candidates: Vec<Candidate> = cards.iter().map(Gpu::candidate).collect();
    order(&candidates, usize::try_from(default).unwrap_or(0))
        .into_iter()
        .map(|index| cards[index].clone())
        .collect()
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
    /// Loads the network on `card` with its settings, or on the processor for
    /// `None`. The caller decides what to do when the card does not work.
    pub fn load(scale: Scale, card: Option<(Gpu, Settings)>) -> Result<Self> {
        let engine = match card {
            Some(_) => Engine::start()?,
            None => Engine::processor()?,
        };
        // The instance may have been made again since the card was listed, after
        // a driver reset for example, and the cards numbered anew.
        let card = match card {
            Some((gpu, settings)) => {
                let Some(index) = engine.find(&gpu) else {
                    bail!("The graphics card is gone.");
                };
                Some((Gpu { index, ..gpu }, settings))
            }
            None => None,
        };
        let _watch = card
            .as_ref()
            .map(|_| crate::worker::watch(crate::worker::Limit::Load));
        let functions = engine.functions;
        let (params, weights) = match scale {
            Scale::Two => (PARAMS_2X, &WEIGHTS_2X.0),
            Scale::Four => (PARAMS_4X, &WEIGHTS_4X.0),
        };
        let gpu = card.as_ref().map(|(gpu, _)| gpu.clone());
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
            let pool = gpu
                .as_ref()
                .and_then(|_| Pool::new(functions))
                .map(Arc::new);
            let option = (functions.option_create)();
            if !option.is_null() {
                (functions.option_set_threads)(option, threads as c_int);
                (functions.option_set_vulkan)(option, c_int::from(gpu.is_some()));
                let settings = card.as_ref().map(|(_, settings)| *settings);
                (functions.option_set_winograd)(
                    option,
                    c_int::from(settings.is_none_or(|settings| settings.winograd)),
                );
                (functions.option_set_fp16_arithmetic)(
                    option,
                    c_int::from(settings.is_some_and(|settings| settings.half)),
                );
                if let Some(pool) = &pool {
                    (functions.option_set_blob_allocator)(option, pool.raw);
                }
                (functions.net_set_option)(raw, option);
                (functions.option_destroy)(option);
            }
            if let Some(gpu) = &gpu {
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
    #[cfg(test)]
    pub fn gpu(&self) -> Option<Gpu> {
        self.gpu.clone()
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
        Ok(self.run_timed(input)?.0)
    }

    /// Like `run`, and says how long the run itself took, without the wait for
    /// other programs to leave the card.
    pub fn run_timed(&self, input: &Input) -> Result<(Output, Duration)> {
        // One run at a time on the card, across wheels too. Waiting for it is
        // not counted by the watchdog; the kernel frees the lock when we die.
        let _turn = self.gpu.as_ref().and_then(|_| lock_card());
        let _watch = self
            .gpu
            .as_ref()
            .map(|_| crate::worker::watch(crate::worker::Limit::Run));
        if self.gpu.is_some() {
            crate::worker::on_run()?;
        }
        let functions = self.functions;
        let (width, height) = (input.width, input.height);
        let start = Instant::now();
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
            Ok((output, start.elapsed()))
        }
    }
}

/// Waits for the turn on the graphics card among all the programs of the user.
/// `None` where the file cannot be had: the work goes on without.
fn lock_card() -> Option<Flock<File>> {
    // The tests must not wait for, or hold up, the user's own wheels.
    if cfg!(test) {
        return None;
    }
    lock_file(&crate::daemon::runtime_dir().join("hyprland-converter.card"))
}

fn lock_file(path: &Path) -> Option<Flock<File>> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .ok()?;
    loop {
        match Flock::lock(file, FlockArg::LockExclusive) {
            Ok(lock) => return Some(lock),
            Err((back, nix::errno::Errno::EINTR)) => file = back,
            Err(_) => return None,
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
        // A driver that lost its card may hang here.
        let _watch = self
            .gpu
            .as_ref()
            .map(|_| crate::worker::watch(crate::worker::Limit::CardStart));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_is_used_by_one_program_at_a_time() {
        let dir = std::env::temp_dir().join(format!("ncnn-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("card");
        let held = lock_file(&path).unwrap();
        // Another open of the file, as another program has it, has to wait.
        let other = || OpenOptions::new().write(true).open(&path).unwrap();
        assert!(matches!(
            Flock::lock(other(), FlockArg::LockExclusiveNonblock),
            Err((_, nix::errno::Errno::EWOULDBLOCK))
        ));
        drop(held);
        assert!(Flock::lock(other(), FlockArg::LockExclusiveNonblock).is_ok());
        // A file that cannot be opened is no reason to stop.
        assert!(lock_file(&dir.join("missing").join("card")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_processor_loads_no_graphics_driver() {
        let Some(_turn) = crate::upscale::testing::take_turn() else {
            return;
        };
        let net = Net::load(Scale::Two, None).unwrap();
        {
            let instance = INSTANCE.lock().unwrap_or_else(|err| err.into_inner());
            assert_eq!(instance.users, 0);
            assert!(!instance.created);
        }
        // It still works, and leaves nothing to destroy.
        let mut input = net.input(8, 8).unwrap();
        for plane in input.planes() {
            plane.fill(0.5);
        }
        assert_eq!(net.run(&input).unwrap().width, 16);
        drop(net);
        let instance = INSTANCE.lock().unwrap_or_else(|err| err.into_inner());
        assert_eq!(instance.users, 0);
        assert!(Engine::processor().unwrap().usable().is_empty());
    }
}
